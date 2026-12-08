//! "Script all users": one reviewable script that recreates every login
//! role / account on a server together with its memberships and grants, so
//! users can move with a database (pg_dump never includes roles, mysqldump
//! has no per-account export, and a SQL Server backup carries database users
//! but not the logins they map to).
//!
//! The catalog queries live here next to the pure builders that turn their
//! rows into SQL; the dialog only runs the queries and hands the rows over.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_core::CellValue;

use super::{my_literal, mysql_account, pg_ident, pg_literal};

/// Where and when a script was read, printed in its header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptSource {
    /// `host:port` (or the connection name when there is no host).
    pub server: String,
    /// Database the per-database grants were read from (PostgreSQL).
    pub database: Option<String>,
    /// Timestamp as the caller wants it printed (UTC).
    pub generated_at: String,
}

fn header(lines: &mut Vec<String>, engine: &str, source: &ScriptSource) {
    lines.push(format!(
        "-- All users and roles on {engine} server {}",
        source.server
    ));
    if let Some(database) = &source.database {
        lines.push(format!("-- Database-level grants read from: {database}"));
    }
    lines.push(format!("-- Generated: {}", source.generated_at));
    lines.push(
        "-- WARNING: this script can contain password hashes. Treat it like a credential: do not commit or share it."
            .to_string(),
    );
    lines.push("-- Review before running it on the target server.".to_string());
}

fn text(value: Option<&CellValue>) -> String {
    match value {
        None | Some(CellValue::Null) => String::new(),
        Some(CellValue::Bool(b)) => b.to_string(),
        Some(CellValue::I64(n)) => n.to_string(),
        Some(CellValue::F64(f)) => f.to_string(),
        Some(CellValue::String(s)) => s.clone(),
        Some(CellValue::Bytes(b)) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn opt_text(value: Option<&CellValue>) -> Option<String> {
    match value {
        None | Some(CellValue::Null) => None,
        other => Some(text(other)),
    }
}

fn flag(value: Option<&CellValue>) -> bool {
    match value {
        Some(CellValue::Bool(b)) => *b,
        Some(CellValue::I64(n)) => *n != 0,
        Some(CellValue::String(s)) => {
            let s = s.trim();
            s.eq_ignore_ascii_case("t")
                || s.eq_ignore_ascii_case("true")
                || s == "1"
                || s.eq_ignore_ascii_case("y")
                || s.eq_ignore_ascii_case("yes")
        }
        _ => false,
    }
}

fn int(value: Option<&CellValue>) -> Option<i64> {
    match value {
        Some(CellValue::I64(n)) => Some(*n),
        Some(CellValue::F64(f)) => Some(*f as i64),
        Some(CellValue::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

fn comment_out(sql: &str) -> String {
    sql.lines()
        .map(|line| format!("-- {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// PostgreSQL
// ---------------------------------------------------------------------------

/// Every non-built-in role with the attributes `CREATE ROLE` takes. Column 0
/// marks the bootstrap superuser (oid 10), which exists on every cluster.
pub fn pg_roles_query() -> &'static str {
    "SELECT (r.oid = 10) AS bootstrap, r.rolname, r.rolsuper, r.rolinherit, r.rolcreaterole, r.rolcreatedb, r.rolcanlogin, r.rolreplication, r.rolbypassrls, r.rolconnlimit, r.rolvaliduntil::text FROM pg_catalog.pg_roles r WHERE r.rolname NOT LIKE 'pg\\_%' ORDER BY r.rolname"
}

/// Password hashes. `pg_authid` is readable by superusers only, so this
/// query failing is expected and the script then carries placeholders.
pub fn pg_password_hashes_query() -> &'static str {
    "SELECT rolname, rolpassword FROM pg_catalog.pg_authid WHERE rolpassword IS NOT NULL AND rolname NOT LIKE 'pg\\_%'"
}

/// `role, member, admin_option` for every membership.
pub fn pg_memberships_query() -> &'static str {
    super::postgres::role_members_query()
}

/// Explicit privileges on the current database (`grantee, privilege, grantable`).
/// The owner's own entries are left out: they come with ownership.
pub fn pg_database_privileges_query() -> &'static str {
    "SELECT r.rolname, a.privilege_type, a.is_grantable FROM pg_catalog.pg_database d CROSS JOIN LATERAL pg_catalog.aclexplode(d.datacl) a JOIN pg_catalog.pg_roles r ON r.oid = a.grantee WHERE d.datname = pg_catalog.current_database() AND a.grantee <> d.datdba ORDER BY 1, 2"
}

/// Explicit schema privileges in the current database
/// (`schema, grantee, privilege, grantable`).
pub fn pg_schema_privileges_query() -> &'static str {
    "SELECT n.nspname, r.rolname, a.privilege_type, a.is_grantable FROM pg_catalog.pg_namespace n CROSS JOIN LATERAL pg_catalog.aclexplode(n.nspacl) a JOIN pg_catalog.pg_roles r ON r.oid = a.grantee WHERE n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%' AND a.grantee <> n.nspowner ORDER BY 1, 2, 3"
}

/// Explicit table/view/sequence privileges in the current database
/// (`schema, object, kind, grantee, privilege, grantable`).
pub fn pg_object_privileges_query() -> &'static str {
    "SELECT n.nspname, c.relname, CASE WHEN c.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END AS kind, r.rolname, a.privilege_type, a.is_grantable FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace CROSS JOIN LATERAL pg_catalog.aclexplode(c.relacl) a JOIN pg_catalog.pg_roles r ON r.oid = a.grantee WHERE c.relkind IN ('r', 'v', 'm', 'f', 'p', 'S') AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%' AND a.grantee <> c.relowner ORDER BY 1, 2, 4, 5"
}

/// Explicit function and procedure ACLs in the current database, one row per
/// non-owner, non-PUBLIC grantee (or a single row with NULL grantee when
/// there is none) so a routine whose PUBLIC EXECUTE was revoked still shows
/// up: `schema, name, identity args, kind, public_execute, grantee, grantable`.
/// Routines that belong to an extension are left to the extension.
pub fn pg_routine_privileges_query() -> &'static str {
    "SELECT n.nspname, p.proname, pg_catalog.pg_get_function_identity_arguments(p.oid) AS args, CASE WHEN p.prokind = 'p' THEN 'PROCEDURE' ELSE 'FUNCTION' END AS kind, EXISTS (SELECT 1 FROM pg_catalog.aclexplode(p.proacl) x WHERE x.grantee = 0 AND x.privilege_type = 'EXECUTE') AS public_execute, r.rolname, a.is_grantable FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace LEFT JOIN LATERAL (SELECT e.grantee, e.is_grantable FROM pg_catalog.aclexplode(p.proacl) e WHERE e.grantee <> 0 AND e.grantee <> p.proowner AND e.privilege_type = 'EXECUTE') a ON true LEFT JOIN pg_catalog.pg_roles r ON r.oid = a.grantee WHERE p.proacl IS NOT NULL AND n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%' AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::pg_catalog.regclass AND d.objid = p.oid AND d.deptype = 'e') ORDER BY 1, 2, 3, 6"
}

/// Per-role settings (`ALTER ROLE … [IN DATABASE …] SET`), one row per
/// setting: `role, database (NULL for every database), name=value`.
/// Settings for every role in a database (`ALTER DATABASE … SET`) are not
/// role settings and are left out.
pub fn pg_role_settings_query() -> &'static str {
    "SELECT r.rolname, d.datname, c.setting FROM pg_catalog.pg_db_role_setting s JOIN pg_catalog.pg_roles r ON r.oid = s.setrole LEFT JOIN pg_catalog.pg_database d ON d.oid = s.setdatabase CROSS JOIN LATERAL pg_catalog.unnest(s.setconfig) AS c(setting) WHERE s.setrole <> 0 AND r.rolname NOT LIKE 'pg\\_%' ORDER BY 1, 2 NULLS FIRST, 3"
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PgRole {
    pub name: String,
    pub bootstrap: bool,
    pub superuser: bool,
    pub inherit: bool,
    pub createrole: bool,
    pub createdb: bool,
    pub login: bool,
    pub replication: bool,
    pub bypassrls: bool,
    /// -1 means no limit.
    pub connection_limit: i64,
    pub valid_until: Option<String>,
}

pub fn parse_pg_roles(rows: &[Vec<CellValue>]) -> Vec<PgRole> {
    rows.iter()
        .filter_map(|row| {
            let name = text(row.get(1));
            if name.is_empty() || name.starts_with("pg_") {
                return None;
            }
            Some(PgRole {
                bootstrap: flag(row.first()),
                name,
                superuser: flag(row.get(2)),
                inherit: flag(row.get(3)),
                createrole: flag(row.get(4)),
                createdb: flag(row.get(5)),
                login: flag(row.get(6)),
                replication: flag(row.get(7)),
                bypassrls: flag(row.get(8)),
                connection_limit: int(row.get(9)).unwrap_or(-1),
                valid_until: opt_text(row.get(10)).filter(|v| !v.is_empty()),
            })
        })
        .collect()
}

/// `rolname -> hash` from [`pg_password_hashes_query`].
pub fn parse_pg_password_hashes(rows: &[Vec<CellValue>]) -> BTreeMap<String, String> {
    rows.iter()
        .filter_map(|row| {
            let name = text(row.first());
            let hash = opt_text(row.get(1))?;
            (!name.is_empty() && !hash.is_empty()).then_some((name, hash))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgMembership {
    pub role: String,
    pub member: String,
    pub admin: bool,
}

/// Memberships of user roles. Members named `pg_*` are the server's own
/// wiring (pg_monitor in pg_read_all_settings, …) and are skipped; granting a
/// built-in role *to* a user role is kept.
pub fn parse_pg_memberships(rows: &[Vec<CellValue>]) -> Vec<PgMembership> {
    rows.iter()
        .filter_map(|row| {
            let role = text(row.first());
            let member = text(row.get(1));
            if role.is_empty() || member.is_empty() || member.starts_with("pg_") {
                return None;
            }
            Some(PgMembership {
                role,
                member,
                admin: flag(row.get(2)),
            })
        })
        .collect()
}

/// One explicit privilege held by a role on a database, schema or relation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PgPrivilege {
    pub target: PgGrantTarget,
    pub grantee: String,
    pub privilege: String,
    pub grantable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum PgGrantTarget {
    Database(String),
    Schema(String),
    /// `kind` is `TABLE` or `SEQUENCE`.
    Relation {
        kind: String,
        schema: String,
        name: String,
    },
    /// `kind` is `FUNCTION` or `PROCEDURE`; `args` is the server's own
    /// identity-argument list (`integer, text`).
    Routine {
        kind: String,
        schema: String,
        name: String,
        args: String,
    },
}

impl PgGrantTarget {
    fn render(&self) -> String {
        match self {
            Self::Database(name) => format!("DATABASE {}", pg_ident(name)),
            Self::Schema(name) => format!("SCHEMA {}", pg_ident(name)),
            Self::Relation { kind, schema, name } => {
                let kind = if kind.eq_ignore_ascii_case("SEQUENCE") {
                    "SEQUENCE"
                } else {
                    "TABLE"
                };
                format!("{kind} {}.{}", pg_ident(schema), pg_ident(name))
            }
            Self::Routine {
                kind,
                schema,
                name,
                args,
            } => {
                let kind = if kind.eq_ignore_ascii_case("PROCEDURE") {
                    "PROCEDURE"
                } else {
                    "FUNCTION"
                };
                format!("{kind} {}.{}({args})", pg_ident(schema), pg_ident(name))
            }
        }
    }
}

/// Privilege keywords as `aclexplode` spells them; anything else is dropped
/// rather than pasted into the script.
fn known_pg_privilege(privilege: &str) -> Option<&'static str> {
    const KNOWN: &[&str] = &[
        "SELECT",
        "INSERT",
        "UPDATE",
        "DELETE",
        "TRUNCATE",
        "REFERENCES",
        "TRIGGER",
        "MAINTAIN",
        "USAGE",
        "CREATE",
        "CONNECT",
        "TEMPORARY",
        "EXECUTE",
    ];
    KNOWN
        .iter()
        .find(|known| known.eq_ignore_ascii_case(privilege.trim()))
        .copied()
}

pub fn parse_pg_database_privileges(database: &str, rows: &[Vec<CellValue>]) -> Vec<PgPrivilege> {
    rows.iter()
        .filter_map(|row| {
            Some(PgPrivilege {
                target: PgGrantTarget::Database(database.to_string()),
                grantee: non_empty(text(row.first()))?,
                privilege: non_empty(text(row.get(1)))?,
                grantable: flag(row.get(2)),
            })
        })
        .collect()
}

pub fn parse_pg_schema_privileges(rows: &[Vec<CellValue>]) -> Vec<PgPrivilege> {
    rows.iter()
        .filter_map(|row| {
            Some(PgPrivilege {
                target: PgGrantTarget::Schema(non_empty(text(row.first()))?),
                grantee: non_empty(text(row.get(1)))?,
                privilege: non_empty(text(row.get(2)))?,
                grantable: flag(row.get(3)),
            })
        })
        .collect()
}

pub fn parse_pg_object_privileges(rows: &[Vec<CellValue>]) -> Vec<PgPrivilege> {
    rows.iter()
        .filter_map(|row| {
            Some(PgPrivilege {
                target: PgGrantTarget::Relation {
                    schema: non_empty(text(row.first()))?,
                    name: non_empty(text(row.get(1)))?,
                    kind: text(row.get(2)),
                },
                grantee: non_empty(text(row.get(3)))?,
                privilege: non_empty(text(row.get(4)))?,
                grantable: flag(row.get(5)),
            })
        })
        .collect()
}

/// Function and procedure grants from [`pg_routine_privileges_query`]:
/// `(grants, routines whose PUBLIC EXECUTE was revoked)`. PUBLIC's default
/// EXECUTE is not scripted (every new routine has it); its absence is.
pub fn parse_pg_routine_privileges(
    rows: &[Vec<CellValue>],
) -> (Vec<PgPrivilege>, Vec<PgGrantTarget>) {
    let mut grants = Vec::new();
    let mut revoked = BTreeSet::new();
    for row in rows {
        let (Some(schema), Some(name)) =
            (non_empty(text(row.first())), non_empty(text(row.get(1))))
        else {
            continue;
        };
        let args = text(row.get(2));
        // The argument list is pasted into the script, so it must look like
        // one: no statement terminators or comment starts.
        if args.contains(';') || args.contains("--") || args.contains("/*") {
            continue;
        }
        let target = PgGrantTarget::Routine {
            schema,
            name,
            args,
            kind: text(row.get(3)),
        };
        if !flag(row.get(4)) {
            revoked.insert(target.clone());
        }
        if let Some(grantee) = non_empty(text(row.get(5))) {
            grants.push(PgPrivilege {
                target,
                grantee,
                privilege: "EXECUTE".to_string(),
                grantable: flag(row.get(6)),
            });
        }
    }
    (grants, revoked.into_iter().collect())
}

/// One `ALTER ROLE … SET` from [`pg_role_settings_query`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgRoleSetting {
    pub role: String,
    /// `None`: applies in every database.
    pub database: Option<String>,
    pub name: String,
    pub value: String,
}

pub fn parse_pg_role_settings(rows: &[Vec<CellValue>]) -> Vec<PgRoleSetting> {
    rows.iter()
        .filter_map(|row| {
            let role = non_empty(text(row.first()))?;
            let setting = text(row.get(2));
            let (name, value) = setting.split_once('=')?;
            let name = name.trim();
            let valid_name = !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
            valid_name.then(|| PgRoleSetting {
                role,
                database: opt_text(row.get(1)).filter(|d| !d.is_empty()),
                name: name.to_string(),
                value: value.to_string(),
            })
        })
        .collect()
}

/// Settings whose stored value is a list of separately quoted items; the
/// rest are one string.
const PG_LIST_SETTINGS: &[&str] = &[
    "search_path",
    "temp_tablespaces",
    "session_preload_libraries",
    "local_preload_libraries",
    "shared_preload_libraries",
];

/// Split a stored list setting (`"$user", public`) into its items,
/// unquoting double-quoted ones.
fn split_pg_list(value: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => items.push(std::mem::take(&mut current)),
            c if c.is_whitespace() && !quoted && current.is_empty() => {}
            c => current.push(c),
        }
    }
    items.push(current);
    items
        .into_iter()
        .map(|item| item.trim_end().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

fn pg_setting_statement(setting: &PgRoleSetting) -> String {
    let value = if PG_LIST_SETTINGS
        .iter()
        .any(|list| list.eq_ignore_ascii_case(&setting.name))
    {
        let items = split_pg_list(&setting.value);
        if items.is_empty() {
            "''".to_string()
        } else {
            items
                .iter()
                .map(|item| pg_literal(item))
                .collect::<Vec<_>>()
                .join(", ")
        }
    } else {
        pg_literal(&setting.value)
    };
    match &setting.database {
        Some(database) => format!(
            "ALTER ROLE {} IN DATABASE {} SET {} = {value};",
            pg_ident(&setting.role),
            pg_ident(database),
            setting.name
        ),
        None => format!(
            "ALTER ROLE {} SET {} = {value};",
            pg_ident(&setting.role),
            setting.name
        ),
    }
}

fn non_empty(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

/// Everything the PostgreSQL script is built from.
#[derive(Debug, Clone, Default)]
pub struct PgScriptInput {
    pub roles: Vec<PgRole>,
    /// `None` when `pg_authid` could not be read (not a superuser).
    pub password_hashes: Option<BTreeMap<String, String>>,
    pub memberships: Vec<PgMembership>,
    pub privileges: Vec<PgPrivilege>,
    /// Functions and procedures whose default PUBLIC EXECUTE was revoked.
    pub public_revokes: Vec<PgGrantTarget>,
    /// `ALTER ROLE … SET` settings.
    pub role_settings: Vec<PgRoleSetting>,
    /// Sections that could not be read, as `(section, error)`; each becomes
    /// a comment so a partial script says what it is missing.
    pub failures: Vec<(String, String)>,
}

fn pg_role_attributes(role: &PgRole) -> String {
    let mut attrs = vec![
        if role.login { "LOGIN" } else { "NOLOGIN" },
        if role.superuser {
            "SUPERUSER"
        } else {
            "NOSUPERUSER"
        },
        if role.createdb {
            "CREATEDB"
        } else {
            "NOCREATEDB"
        },
        if role.createrole {
            "CREATEROLE"
        } else {
            "NOCREATEROLE"
        },
        if role.inherit { "INHERIT" } else { "NOINHERIT" },
        if role.replication {
            "REPLICATION"
        } else {
            "NOREPLICATION"
        },
        if role.bypassrls {
            "BYPASSRLS"
        } else {
            "NOBYPASSRLS"
        },
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    if role.connection_limit >= 0 {
        attrs.push(format!("CONNECTION LIMIT {}", role.connection_limit));
    }
    if let Some(valid_until) = &role.valid_until {
        attrs.push(format!("VALID UNTIL {}", pg_literal(valid_until)));
    }
    attrs.join(" ")
}

/// The whole PostgreSQL script: roles, then memberships, then grants.
pub fn postgres_script(source: &ScriptSource, input: &PgScriptInput) -> String {
    let mut lines = Vec::new();
    header(&mut lines, "PostgreSQL", source);
    match &input.password_hashes {
        Some(_) => lines.push(
            "-- Password hashes were read from pg_authid and are included below.".to_string(),
        ),
        None => lines.push(
            "-- Password hashes are only readable by a superuser (pg_authid); login roles get a commented placeholder instead."
                .to_string(),
        ),
    }
    lines.push("-- Built-in pg_* roles are skipped.".to_string());
    for (section, error) in &input.failures {
        lines.push(format!("-- Could not read {section}: {}", one_line(error)));
    }

    lines.push(String::new());
    lines.push("-- Roles".to_string());
    for role in &input.roles {
        let mut statement = format!(
            "CREATE ROLE {} WITH {}",
            pg_ident(&role.name),
            pg_role_attributes(role)
        );
        let hash = input
            .password_hashes
            .as_ref()
            .and_then(|hashes| hashes.get(&role.name));
        if let Some(hash) = hash {
            statement.push_str(&format!(" PASSWORD {}", pg_literal(hash)));
        }
        statement.push(';');
        if role.bootstrap {
            lines.push(format!(
                "-- {}: the bootstrap superuser already exists on every server; uncomment only if you mean to change it there.",
                role.name
            ));
            lines.push(comment_out(&statement));
            continue;
        }
        lines.push(statement);
        if role.login && hash.is_none() && input.password_hashes.is_none() {
            lines.push(format!(
                "-- ALTER ROLE {} PASSWORD '<set a password>';",
                pg_ident(&role.name)
            ));
        }
    }

    let known_roles: BTreeSet<&str> = input.roles.iter().map(|r| r.name.as_str()).collect();
    let bootstrap: BTreeSet<&str> = input
        .roles
        .iter()
        .filter(|r| r.bootstrap)
        .map(|r| r.name.as_str())
        .collect();

    let settings: Vec<&PgRoleSetting> = input
        .role_settings
        .iter()
        .filter(|setting| known_roles.contains(setting.role.as_str()))
        .collect();
    if !settings.is_empty() {
        lines.push(String::new());
        lines.push("-- Role settings".to_string());
        for setting in settings {
            let statement = pg_setting_statement(setting);
            lines.push(if bootstrap.contains(setting.role.as_str()) {
                comment_out(&statement)
            } else {
                statement
            });
        }
    }

    if !input.memberships.is_empty() {
        lines.push(String::new());
        lines.push("-- Role memberships".to_string());
        for membership in &input.memberships {
            if !known_roles.contains(membership.member.as_str()) {
                continue;
            }
            let mut statement = format!(
                "GRANT {} TO {}",
                pg_ident(&membership.role),
                pg_ident(&membership.member)
            );
            if membership.admin {
                statement.push_str(" WITH ADMIN OPTION");
            }
            statement.push(';');
            if bootstrap.contains(membership.member.as_str()) {
                statement = comment_out(&statement);
            }
            lines.push(statement);
        }
    }

    // Group privileges per (target, grantee, grantable) so one GRANT lists
    // every privilege, in a stable order.
    let mut grouped: BTreeMap<(PgGrantTarget, String, bool), BTreeSet<&'static str>> =
        BTreeMap::new();
    for privilege in &input.privileges {
        if bootstrap.contains(privilege.grantee.as_str()) {
            continue;
        }
        if let Some(keyword) = known_pg_privilege(&privilege.privilege) {
            grouped
                .entry((
                    privilege.target.clone(),
                    privilege.grantee.clone(),
                    privilege.grantable,
                ))
                .or_default()
                .insert(keyword);
        }
    }
    if !grouped.is_empty() || !input.public_revokes.is_empty() {
        lines.push(String::new());
        if let Some(database) = &source.database {
            lines.push(format!(
                "-- Privileges in database {database} (connect to it before running this part)"
            ));
        } else {
            lines.push("-- Privileges".to_string());
        }
        for ((target, grantee, grantable), privileges) in grouped {
            let mut statement = format!(
                "GRANT {} ON {} TO {}",
                privileges.into_iter().collect::<Vec<_>>().join(", "),
                target.render(),
                pg_ident(&grantee)
            );
            if grantable {
                statement.push_str(" WITH GRANT OPTION");
            }
            statement.push(';');
            lines.push(statement);
        }
        for target in &input.public_revokes {
            lines.push(format!(
                "REVOKE EXECUTE ON {} FROM PUBLIC;",
                target.render()
            ));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------------------------------------------------------------------
// MySQL / MariaDB
// ---------------------------------------------------------------------------

/// Accounts with their auth plugin and hex-encoded hash (the fallback when
/// `SHOW CREATE USER` returns a binary hash that cannot be shown as text).
pub fn mysql_accounts_query() -> &'static str {
    "SELECT User, Host, plugin, HEX(authentication_string), account_locked FROM mysql.user ORDER BY User, Host"
}

/// MariaDB keeps roles in `mysql.user` too, flagged by `is_role`; they are
/// created with `CREATE ROLE`, and `SHOW CREATE USER` refuses them.
pub fn mariadb_accounts_query() -> &'static str {
    "SELECT User, Host, plugin, HEX(authentication_string), 'N' AS account_locked, is_role FROM mysql.user ORDER BY User, Host"
}

pub fn show_create_user_sql(user: &str, host: &str) -> String {
    format!("SHOW CREATE USER {}", mysql_account(user, Some(host)))
}

/// `SHOW GRANTS` for an account, or for a MariaDB role (which has no host).
pub fn show_grants_for_sql(user: &str, host: &str, is_role: bool) -> String {
    if is_role {
        format!("SHOW GRANTS FOR {}", my_literal(user))
    } else {
        super::mysql::show_grants_sql(user, host)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MyAccount {
    pub user: String,
    pub host: String,
    pub plugin: String,
    /// Hex of `authentication_string` (no `0x`).
    pub hash_hex: String,
    pub locked: bool,
    /// MariaDB role.
    pub is_role: bool,
}

pub fn parse_my_accounts(rows: &[Vec<CellValue>]) -> Vec<MyAccount> {
    rows.iter()
        .map(|row| MyAccount {
            user: text(row.first()),
            host: text(row.get(1)),
            plugin: text(row.get(2)),
            hash_hex: text(row.get(3)),
            locked: flag(row.get(4)),
            is_role: flag(row.get(5)),
        })
        .collect()
}

/// Server-internal accounts that every install already has.
pub const MYSQL_SYSTEM_ACCOUNTS: &[&str] = &[
    "mysql.sys",
    "mysql.session",
    "mysql.infoschema",
    "mariadb.sys",
];

pub fn is_mysql_system_account(user: &str) -> bool {
    MYSQL_SYSTEM_ACCOUNTS
        .iter()
        .any(|system| system.eq_ignore_ascii_case(user))
}

/// What the server said about one account.
#[derive(Debug, Clone, PartialEq)]
pub struct MyAccountScript {
    pub account: MyAccount,
    /// The `SHOW CREATE USER` cell (a `Bytes` cell means the hash was
    /// binary), or the error that query returned.
    pub create: Result<Option<CellValue>, String>,
    /// `SHOW GRANTS` lines, or the error.
    pub grants: Result<Vec<String>, String>,
}

pub fn parse_show_grants(rows: &[Vec<CellValue>]) -> Vec<String> {
    rows.iter()
        .map(|row| text(row.first()))
        .filter(|line| !line.trim().is_empty())
        .collect()
}

fn with_semicolon(statement: &str) -> String {
    let trimmed = statement.trim_end();
    if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    }
}

/// `CREATE USER` for one account: the server's own `SHOW CREATE USER` text
/// when it is plain text; rebuilt from the plugin + hex hash when the hash
/// came back as binary (caching_sha2_password).
fn my_create_statement(entry: &MyAccountScript) -> Result<String, String> {
    let account = &entry.account;
    if account.is_role {
        return Ok(format!("CREATE ROLE {};", my_literal(&account.user)));
    }
    match &entry.create {
        Ok(Some(CellValue::String(sql))) if !sql.trim().is_empty() => Ok(with_semicolon(sql)),
        Ok(Some(CellValue::Bytes(_))) => {
            let mut sql = format!(
                "CREATE USER {}",
                mysql_account(&account.user, Some(&account.host))
            );
            if !account.plugin.is_empty() {
                sql.push_str(&format!(" IDENTIFIED WITH {}", my_literal(&account.plugin)));
                if !account.hash_hex.is_empty()
                    && account.hash_hex.chars().all(|c| c.is_ascii_hexdigit())
                {
                    sql.push_str(&format!(" AS 0x{}", account.hash_hex));
                }
            }
            if account.locked {
                sql.push_str(" ACCOUNT LOCK");
            }
            Ok(format!(
                "-- {}: rebuilt from mysql.user because the password hash is binary; TLS, resource and expiry options were not copied.\n{sql};",
                mysql_account(&account.user, Some(&account.host))
            ))
        }
        Ok(_) => Err("SHOW CREATE USER returned nothing".to_string()),
        Err(error) => Err(error.clone()),
    }
}

/// The whole MySQL/MariaDB script: accounts first (roles, then users, then
/// users whose `DEFAULT ROLE` needs those roles to exist), then every grant.
pub fn mysql_script(source: &ScriptSource, engine: &str, entries: &[MyAccountScript]) -> String {
    let mut lines = Vec::new();
    header(&mut lines, engine, source);
    let skipped: Vec<String> = entries
        .iter()
        .filter(|e| is_mysql_system_account(&e.account.user))
        .map(|e| mysql_account(&e.account.user, Some(&e.account.host)))
        .collect();
    if !skipped.is_empty() {
        lines.push(format!(
            "-- Skipped system accounts: {}",
            skipped.join(", ")
        ));
    }
    let anonymous = entries
        .iter()
        .filter(|e| e.account.user.is_empty() && !e.account.is_role)
        .count();
    if anonymous > 0 {
        lines.push(format!(
            "-- {anonymous} anonymous {} skipped (''@host).",
            if anonymous == 1 {
                "account"
            } else {
                "accounts"
            }
        ));
    }
    lines.push("-- root accounts are included commented out.".to_string());

    let kept: Vec<&MyAccountScript> = entries
        .iter()
        .filter(|e| !is_mysql_system_account(&e.account.user) && !e.account.user.is_empty())
        .collect();
    let is_root = |e: &MyAccount| e.user == "root";

    let mut creates: Vec<(u8, String)> = Vec::new();
    for entry in &kept {
        let label = if entry.account.is_role {
            my_literal(&entry.account.user)
        } else {
            mysql_account(&entry.account.user, Some(&entry.account.host))
        };
        match my_create_statement(entry) {
            Ok(sql) => {
                let rank = if entry.account.is_role {
                    0
                } else if sql.to_ascii_uppercase().contains("DEFAULT ROLE") {
                    2
                } else {
                    1
                };
                let sql = if is_root(&entry.account) {
                    comment_out(&sql)
                } else {
                    sql
                };
                creates.push((rank, sql));
            }
            Err(error) => creates.push((
                1,
                format!(
                    "-- {label}: could not read the account definition: {}",
                    one_line(&error)
                ),
            )),
        }
    }
    creates.sort_by_key(|(rank, _)| *rank);

    lines.push(String::new());
    lines.push("-- Accounts".to_string());
    lines.extend(creates.into_iter().map(|(_, sql)| sql));

    lines.push(String::new());
    lines.push("-- Grants".to_string());
    for entry in &kept {
        let label = if entry.account.is_role {
            my_literal(&entry.account.user)
        } else {
            mysql_account(&entry.account.user, Some(&entry.account.host))
        };
        match &entry.grants {
            Ok(grants) => {
                for grant in grants {
                    let sql = with_semicolon(grant);
                    lines.push(if is_root(&entry.account) {
                        comment_out(&sql)
                    } else {
                        sql
                    });
                }
            }
            Err(error) => lines.push(format!(
                "-- {label}: could not read grants: {}",
                one_line(error)
            )),
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// SQL Server
// ---------------------------------------------------------------------------

/// `[name]` with `]` doubled.
fn ms_ident(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// Engine edition (5 = Azure SQL Database) and the current database.
pub fn mssql_environment_query() -> &'static str {
    "SELECT CAST(SERVERPROPERTY('EngineEdition') AS int) AS engine_edition, DB_NAME() AS database_name"
}

/// `SERVERPROPERTY('EngineEdition')` of Azure SQL Database, where a user
/// database cannot see the server's logins.
pub const MSSQL_AZURE_SQL_DATABASE_EDITION: i64 = 5;

/// Every SQL, Windows and Entra login, the sp_help_revlogin way: the hash
/// comes from `LOGINPROPERTY(…, 'PasswordHash')`, which is NULL unless the
/// caller has CONTROL SERVER (or VIEW SERVER STATE plus VIEW ANY
/// DEFINITION on newer releases). Hash and SID come back as `0x…` text:
/// `name, type, is_disabled, default_database, default_language, hash, sid,
/// check_policy, check_expiration`.
pub fn mssql_logins_query() -> &'static str {
    "SELECT p.name, p.type, p.is_disabled, p.default_database_name, p.default_language_name, CONVERT(varchar(514), CAST(LOGINPROPERTY(p.name, 'PasswordHash') AS varbinary(256)), 1) AS password_hash, CONVERT(varchar(514), p.sid, 1) AS sid, l.is_policy_checked, l.is_expiration_checked FROM sys.server_principals p LEFT JOIN sys.sql_logins l ON l.principal_id = p.principal_id WHERE p.type IN ('S', 'U', 'G', 'E', 'X') ORDER BY p.name"
}

/// User-defined server roles.
pub fn mssql_server_roles_query() -> &'static str {
    "SELECT name FROM sys.server_principals WHERE type = 'R' AND is_fixed_role = 0 AND name <> 'public' ORDER BY name"
}

/// `role, member` for every server role membership.
pub fn mssql_server_role_members_query() -> &'static str {
    "SELECT r.name, m.name FROM sys.server_role_members rm JOIN sys.server_principals r ON r.principal_id = rm.role_principal_id JOIN sys.server_principals m ON m.principal_id = rm.member_principal_id ORDER BY 1, 2"
}

/// Users of the current database with the login they map to:
/// `name, type, authentication_type, login, default_schema`. Azure SQL
/// Database cannot join to the server's logins, so `azure` leaves the login
/// column NULL.
pub fn mssql_users_query(azure: bool) -> &'static str {
    if azure {
        "SELECT dp.name, dp.type, dp.authentication_type_desc, CAST(NULL AS sysname) AS login_name, dp.default_schema_name FROM sys.database_principals dp WHERE dp.type IN ('S', 'U', 'G', 'E', 'X') ORDER BY dp.name"
    } else {
        "SELECT dp.name, dp.type, dp.authentication_type_desc, sp.name AS login_name, dp.default_schema_name FROM sys.database_principals dp LEFT JOIN sys.server_principals sp ON sp.sid = dp.sid WHERE dp.type IN ('S', 'U', 'G', 'E', 'X') ORDER BY dp.name"
    }
}

/// User-defined roles of the current database.
pub fn mssql_database_roles_query() -> &'static str {
    "SELECT name FROM sys.database_principals WHERE type = 'R' AND is_fixed_role = 0 AND name <> 'public' ORDER BY name"
}

/// `role, member` for every database role membership.
pub fn mssql_database_role_members_query() -> &'static str {
    "SELECT r.name, m.name FROM sys.database_role_members rm JOIN sys.database_principals r ON r.principal_id = rm.role_principal_id JOIN sys.database_principals m ON m.principal_id = rm.member_principal_id ORDER BY 1, 2"
}

/// Database, schema and object (incl. column) permissions of the current
/// database, without the grants that ship on system objects:
/// `class, state, permission, grantee, schema, object, column`.
pub fn mssql_permissions_query() -> &'static str {
    "SELECT p.class, p.state, p.permission_name, pr.name AS grantee, CASE p.class WHEN 1 THEN OBJECT_SCHEMA_NAME(p.major_id) WHEN 3 THEN SCHEMA_NAME(p.major_id) END AS schema_name, CASE WHEN p.class = 1 THEN OBJECT_NAME(p.major_id) END AS object_name, CASE WHEN p.class = 1 AND p.minor_id > 0 THEN COL_NAME(p.major_id, p.minor_id) END AS column_name FROM sys.database_permissions p JOIN sys.database_principals pr ON pr.principal_id = p.grantee_principal_id WHERE p.class IN (0, 1, 3) AND (p.class <> 1 OR (p.major_id > 0 AND OBJECTPROPERTY(p.major_id, 'IsMSShipped') = 0)) AND (p.class <> 3 OR SCHEMA_NAME(p.major_id) NOT IN ('sys', 'INFORMATION_SCHEMA')) ORDER BY 4, 1, 5, 6, 7, 3"
}

/// Server-level permissions (not on Azure SQL Database): on the server
/// itself (class 100), on a login or server role (101) and on an endpoint
/// (105), for logins and user-defined or `public` server roles:
/// `class, state, permission, grantee, target, target_type`.
pub fn mssql_server_permissions_query() -> &'static str {
    "SELECT p.class, p.state, p.permission_name, pr.name AS grantee, CASE p.class WHEN 101 THEN tp.name WHEN 105 THEN e.name END AS target_name, CASE WHEN p.class = 101 THEN tp.type END AS target_type FROM sys.server_permissions p JOIN sys.server_principals pr ON pr.principal_id = p.grantee_principal_id LEFT JOIN sys.server_principals tp ON p.class = 101 AND tp.principal_id = p.major_id LEFT JOIN sys.endpoints e ON p.class = 105 AND e.endpoint_id = p.major_id WHERE p.class IN (100, 101, 105) AND pr.type IN ('S', 'U', 'G', 'E', 'X', 'R') ORDER BY 4, 1, 5, 3"
}

/// Principals every SQL Server already has: certificate-signed `##MS_…##`
/// logins, service SIDs and `NT AUTHORITY\…` accounts.
pub fn is_mssql_system_login(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    (upper.starts_with("##") && upper.ends_with("##"))
        || upper.starts_with("NT SERVICE\\")
        || upper.starts_with("NT AUTHORITY\\")
}

/// Users every database already has.
pub const MSSQL_SYSTEM_USERS: &[&str] = &["dbo", "guest", "INFORMATION_SCHEMA", "sys"];

pub fn is_mssql_system_user(name: &str) -> bool {
    MSSQL_SYSTEM_USERS
        .iter()
        .any(|system| system.eq_ignore_ascii_case(name))
        || is_mssql_system_login(name)
}

/// A `0x…` hex literal from a cell that holds either the `CONVERT(…, 1)`
/// text or the raw bytes; anything else is refused rather than pasted.
fn hex_literal(value: Option<&CellValue>) -> Option<String> {
    match value {
        Some(CellValue::Bytes(bytes)) if !bytes.is_empty() => Some(format!(
            "0x{}",
            bytes.iter().map(|b| format!("{b:02X}")).collect::<String>()
        )),
        Some(CellValue::String(text)) => {
            let digits = text
                .trim()
                .strip_prefix("0x")
                .or_else(|| text.trim().strip_prefix("0X"))?;
            (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit()))
                .then(|| format!("0x{}", digits.to_ascii_uppercase()))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MsLogin {
    pub name: String,
    /// `S` SQL login, `U` Windows user, `G` Windows group, `E`/`X` Entra.
    pub kind: String,
    pub disabled: bool,
    pub default_database: Option<String>,
    pub default_language: Option<String>,
    /// `0x…`; `None` when the caller may not read it.
    pub password_hash: Option<String>,
    pub sid: Option<String>,
    pub check_policy: bool,
    pub check_expiration: bool,
}

impl MsLogin {
    /// `sa`, also after a rename: its SID is always 0x01.
    fn is_sa(&self) -> bool {
        self.name.eq_ignore_ascii_case("sa") || self.sid.as_deref() == Some("0x01")
    }
}

pub fn parse_ms_logins(rows: &[Vec<CellValue>]) -> Vec<MsLogin> {
    rows.iter()
        .filter_map(|row| {
            let name = non_empty(text(row.first()))?;
            Some(MsLogin {
                name,
                kind: text(row.get(1)).trim().to_ascii_uppercase(),
                disabled: flag(row.get(2)),
                default_database: opt_text(row.get(3)).filter(|v| !v.is_empty()),
                default_language: opt_text(row.get(4)).filter(|v| !v.is_empty()),
                password_hash: hex_literal(row.get(5)),
                sid: hex_literal(row.get(6)),
                check_policy: flag(row.get(7)),
                check_expiration: flag(row.get(8)),
            })
        })
        .collect()
}

/// First column of every row (role lists).
pub fn parse_ms_names(rows: &[Vec<CellValue>]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| non_empty(text(row.first())))
        .collect()
}

/// `(role, member)` pairs.
pub fn parse_ms_memberships(rows: &[Vec<CellValue>]) -> Vec<(String, String)> {
    rows.iter()
        .filter_map(|row| Some((non_empty(text(row.first()))?, non_empty(text(row.get(1)))?)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MsUser {
    pub name: String,
    pub kind: String,
    /// `INSTANCE`, `DATABASE`, `WINDOWS`, `EXTERNAL` or `NONE`.
    pub authentication: String,
    pub login: Option<String>,
    pub default_schema: Option<String>,
}

pub fn parse_ms_users(rows: &[Vec<CellValue>]) -> Vec<MsUser> {
    rows.iter()
        .filter_map(|row| {
            Some(MsUser {
                name: non_empty(text(row.first()))?,
                kind: text(row.get(1)).trim().to_ascii_uppercase(),
                authentication: text(row.get(2)).trim().to_ascii_uppercase(),
                login: opt_text(row.get(3)).filter(|v| !v.is_empty()),
                default_schema: opt_text(row.get(4)).filter(|v| !v.is_empty()),
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum MsPermissionTarget {
    Database,
    Schema(String),
    Object {
        schema: String,
        name: String,
        column: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsPermission {
    pub target: MsPermissionTarget,
    /// `G` grant, `W` grant with grant option, `D` deny, `R` revoke.
    pub state: char,
    pub permission: String,
    pub grantee: String,
}

pub fn parse_ms_permissions(rows: &[Vec<CellValue>]) -> Vec<MsPermission> {
    rows.iter()
        .filter_map(|row| {
            let target = match int(row.first())? {
                0 => MsPermissionTarget::Database,
                1 => MsPermissionTarget::Object {
                    schema: non_empty(text(row.get(4)))?,
                    name: non_empty(text(row.get(5)))?,
                    column: opt_text(row.get(6)).filter(|v| !v.is_empty()),
                },
                3 => MsPermissionTarget::Schema(non_empty(text(row.get(4)))?),
                _ => return None,
            };
            let state = text(row.get(1))
                .trim()
                .to_ascii_uppercase()
                .chars()
                .next()?;
            let permission = ms_permission_name(row.get(2))?;
            matches!(state, 'G' | 'W' | 'D' | 'R').then_some(())?;
            Some(MsPermission {
                target,
                state,
                permission,
                grantee: non_empty(text(row.get(3)))?,
            })
        })
        .collect()
}

/// A permission name from a cell, upper-cased. Permission names are
/// upper-case words; anything else is refused rather than pasted into the
/// script.
fn ms_permission_name(value: Option<&CellValue>) -> Option<String> {
    let permission = text(value).trim().to_ascii_uppercase();
    let valid = !permission.is_empty()
        && permission
            .chars()
            .all(|c| c.is_ascii_uppercase() || c == ' ');
    valid.then_some(permission)
}

/// What a server-level permission is on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum MsServerPermissionTarget {
    /// The server itself (`GRANT VIEW SERVER STATE TO …`).
    Server,
    /// `ON LOGIN::[name]`.
    Login(String),
    /// `ON SERVER ROLE::[name]`.
    ServerRole(String),
    /// `ON ENDPOINT::[name]`.
    Endpoint(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsServerPermission {
    pub target: MsServerPermissionTarget,
    /// `G` grant, `W` grant with grant option, `D` deny.
    pub state: char,
    pub permission: String,
    pub grantee: String,
}

/// Rows of [`mssql_server_permissions_query`]. Rows of another class, an
/// unknown state, a permission name that isn't upper-case words, or a
/// missing target are dropped.
pub fn parse_ms_server_permissions(rows: &[Vec<CellValue>]) -> Vec<MsServerPermission> {
    rows.iter()
        .filter_map(|row| {
            let target = match int(row.first())? {
                100 => MsServerPermissionTarget::Server,
                101 => {
                    let name = non_empty(text(row.get(4)))?;
                    if text(row.get(5)).trim().eq_ignore_ascii_case("R") {
                        MsServerPermissionTarget::ServerRole(name)
                    } else {
                        MsServerPermissionTarget::Login(name)
                    }
                }
                105 => MsServerPermissionTarget::Endpoint(non_empty(text(row.get(4)))?),
                _ => return None,
            };
            let state = text(row.get(1))
                .trim()
                .to_ascii_uppercase()
                .chars()
                .next()?;
            matches!(state, 'G' | 'W' | 'D').then_some(())?;
            Some(MsServerPermission {
                target,
                state,
                permission: ms_permission_name(row.get(2))?,
                grantee: non_empty(text(row.get(3)))?,
            })
        })
        .collect()
}

/// Permissions every server's `public` role already has: `VIEW ANY
/// DATABASE` and `CONNECT` on the built-in `TSQL …` endpoints.
fn is_default_public_server_permission(permission: &MsServerPermission) -> bool {
    if !permission.grantee.eq_ignore_ascii_case("public") || permission.state != 'G' {
        return false;
    }
    match &permission.target {
        MsServerPermissionTarget::Server => permission.permission == "VIEW ANY DATABASE",
        MsServerPermissionTarget::Endpoint(endpoint) => {
            permission.permission == "CONNECT" && endpoint.to_ascii_uppercase().starts_with("TSQL ")
        }
        _ => false,
    }
}

fn ms_server_permission_statement(
    state: char,
    permissions: &BTreeSet<String>,
    target: &MsServerPermissionTarget,
    grantee: &str,
) -> String {
    let verb = if state == 'D' { "DENY" } else { "GRANT" };
    let list = permissions.iter().cloned().collect::<Vec<_>>().join(", ");
    let on = match target {
        MsServerPermissionTarget::Server => String::new(),
        MsServerPermissionTarget::Login(name) => format!(" ON LOGIN::{}", ms_ident(name)),
        MsServerPermissionTarget::ServerRole(name) => {
            format!(" ON SERVER ROLE::{}", ms_ident(name))
        }
        MsServerPermissionTarget::Endpoint(name) => format!(" ON ENDPOINT::{}", ms_ident(name)),
    };
    let mut statement = format!("{verb} {list}{on} TO {}", ms_ident(grantee));
    if state == 'W' {
        statement.push_str(" WITH GRANT OPTION");
    }
    statement.push(';');
    statement
}

/// Everything the SQL Server script is built from.
#[derive(Debug, Clone, Default)]
pub struct MsScriptInput {
    /// Azure SQL Database: no server logins or server roles.
    pub azure_sql_database: bool,
    pub logins: Vec<MsLogin>,
    pub server_roles: Vec<String>,
    pub server_role_members: Vec<(String, String)>,
    /// Server-level GRANT / DENY (`sys.server_permissions`).
    pub server_permissions: Vec<MsServerPermission>,
    pub users: Vec<MsUser>,
    pub database_roles: Vec<String>,
    pub database_role_members: Vec<(String, String)>,
    pub permissions: Vec<MsPermission>,
    /// Sections that could not be read, as `(section, error)`.
    pub failures: Vec<(String, String)>,
}

fn ms_login_statement(login: &MsLogin) -> String {
    let name = ms_ident(&login.name);
    let mut options = Vec::new();
    if let Some(sid) = &login.sid
        && login.kind == "S"
    {
        options.push(format!("SID = {sid}"));
    }
    if let Some(database) = &login.default_database {
        options.push(format!("DEFAULT_DATABASE = {}", ms_ident(database)));
    }
    if let Some(language) = &login.default_language {
        options.push(format!("DEFAULT_LANGUAGE = {}", ms_ident(language)));
    }
    match login.kind.as_str() {
        "S" => {
            options.push(format!(
                "CHECK_POLICY = {}",
                if login.check_policy { "ON" } else { "OFF" }
            ));
            options.push(format!(
                "CHECK_EXPIRATION = {}",
                if login.check_expiration { "ON" } else { "OFF" }
            ));
            match &login.password_hash {
                Some(hash) => format!(
                    "CREATE LOGIN {name} WITH PASSWORD = {hash} HASHED, {};",
                    options.join(", ")
                ),
                None => format!(
                    "-- {}: the password hash is unreadable without CONTROL SERVER; set a password and uncomment.\n-- CREATE LOGIN {name} WITH PASSWORD = N'<set a password>', {};",
                    login.name,
                    options.join(", ")
                ),
            }
        }
        "E" | "X" => format!("CREATE LOGIN {name} FROM EXTERNAL PROVIDER;"),
        _ => {
            if options.is_empty() {
                format!("CREATE LOGIN {name} FROM WINDOWS;")
            } else {
                format!(
                    "CREATE LOGIN {name} FROM WINDOWS WITH {};",
                    options.join(", ")
                )
            }
        }
    }
}

fn ms_user_statement(user: &MsUser, azure: bool) -> String {
    let name = ms_ident(&user.name);
    let schema = user
        .default_schema
        .as_ref()
        // Windows groups only take a default schema from SQL Server 2012 on,
        // and dbo is what every user gets anyway.
        .filter(|schema| !schema.eq_ignore_ascii_case("dbo"))
        .map(|schema| format!("DEFAULT_SCHEMA = {}", ms_ident(schema)));
    let with = |extra: Option<String>| -> String {
        let options: Vec<String> = extra.into_iter().chain(schema.clone()).collect();
        if options.is_empty() {
            String::new()
        } else {
            format!(" WITH {}", options.join(", "))
        }
    };
    match user.authentication.as_str() {
        "NONE" => format!("CREATE USER {name} WITHOUT LOGIN{};", with(None)),
        "EXTERNAL" => format!("CREATE USER {name} FROM EXTERNAL PROVIDER{};", with(None)),
        "DATABASE" => format!(
            "-- {}: contained database user; its password cannot be read. Set one and uncomment.\n-- CREATE USER {name}{};",
            user.name,
            with(Some("PASSWORD = N'<set a password>'".to_string()))
        ),
        _ => match &user.login {
            Some(login) => format!(
                "CREATE USER {name} FOR LOGIN {}{};",
                ms_ident(login),
                with(None)
            ),
            None if azure => format!(
                "-- {}: mapped to a login in master. Create that login on the target server, check its name here, and uncomment.\n-- CREATE USER {name} FOR LOGIN {name}{};",
                user.name,
                with(None)
            ),
            None if user.authentication == "WINDOWS" => {
                format!("CREATE USER {name}{};", with(None))
            }
            None => format!(
                "-- {}: orphaned user, no login on this server has its SID. Map it to a login and uncomment.\n-- CREATE USER {name} FOR LOGIN {name}{};",
                user.name,
                with(None)
            ),
        },
    }
}

fn ms_permission_statement(
    state: char,
    permissions: &BTreeSet<String>,
    target: &MsPermissionTarget,
    grantee: &str,
) -> String {
    let verb = match state {
        'D' => "DENY",
        'R' => "REVOKE",
        _ => "GRANT",
    };
    let list = permissions.iter().cloned().collect::<Vec<_>>().join(", ");
    let on = match target {
        MsPermissionTarget::Database => String::new(),
        MsPermissionTarget::Schema(schema) => format!(" ON SCHEMA::{}", ms_ident(schema)),
        MsPermissionTarget::Object {
            schema,
            name,
            column,
        } => {
            let mut on = format!(" ON OBJECT::{}.{}", ms_ident(schema), ms_ident(name));
            if let Some(column) = column {
                on.push_str(&format!(" ({})", ms_ident(column)));
            }
            on
        }
    };
    let preposition = if state == 'R' { "FROM" } else { "TO" };
    let mut statement = format!("{verb} {list}{on} {preposition} {}", ms_ident(grantee));
    if state == 'W' {
        statement.push_str(" WITH GRANT OPTION");
    }
    statement.push(';');
    statement
}

/// The whole SQL Server script: logins, server roles and their members,
/// then the current database's users, roles, memberships and permissions.
pub fn mssql_script(source: &ScriptSource, input: &MsScriptInput) -> String {
    let mut lines = Vec::new();
    header(&mut lines, "SQL Server", source);
    let skipped_logins = input
        .logins
        .iter()
        .filter(|login| is_mssql_system_login(&login.name))
        .count();
    let logins: Vec<&MsLogin> = input
        .logins
        .iter()
        .filter(|login| !is_mssql_system_login(&login.name))
        .collect();
    if input.azure_sql_database {
        lines.push(
            "-- Azure SQL Database: server logins live in the master database and are not scripted here. This script recreates the database's users (contained users included), roles and permissions; create the logins they map to first."
                .to_string(),
        );
    } else {
        let unreadable = logins
            .iter()
            .any(|login| login.kind == "S" && login.password_hash.is_none());
        lines.push(if unreadable {
            "-- Password hashes need CONTROL SERVER (LOGINPROPERTY returned none); SQL logins without one get a commented placeholder.".to_string()
        } else {
            "-- SQL logins keep their password hash and SID, so database users stay mapped after a move.".to_string()
        });
        if skipped_logins > 0 {
            lines.push(format!(
                "-- {skipped_logins} built-in {} skipped (##MS_…##, NT SERVICE\\…, NT AUTHORITY\\…); sa is included commented out.",
                if skipped_logins == 1 {
                    "login"
                } else {
                    "logins"
                }
            ));
        } else {
            lines.push("-- sa is included commented out.".to_string());
        }
    }
    lines.push(
        "-- System database users (dbo, guest, INFORMATION_SCHEMA, sys) are skipped.".to_string(),
    );
    for (section, error) in &input.failures {
        lines.push(format!("-- Could not read {section}: {}", one_line(error)));
    }

    let sa_names: BTreeSet<&str> = logins
        .iter()
        .filter(|login| login.is_sa())
        .map(|login| login.name.as_str())
        .collect();
    let skipped_login_names: BTreeSet<&str> = input
        .logins
        .iter()
        .filter(|login| is_mssql_system_login(&login.name))
        .map(|login| login.name.as_str())
        .collect();

    if !input.azure_sql_database {
        lines.push(String::new());
        lines.push("-- Logins".to_string());
        for login in &logins {
            let mut statement = ms_login_statement(login);
            if login.disabled {
                statement.push_str(&format!("\nALTER LOGIN {} DISABLE;", ms_ident(&login.name)));
            }
            if login.is_sa() {
                lines.push(format!(
                    "-- {}: sa already exists on every server; uncomment only if you mean to change it there.",
                    login.name
                ));
                // Already-commented lines stay as they are.
                lines.push(
                    statement
                        .lines()
                        .map(|line| {
                            if line.starts_with("-- ") {
                                line.to_string()
                            } else {
                                format!("-- {line}")
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                continue;
            }
            lines.push(statement);
        }

        if !input.server_roles.is_empty() {
            lines.push(String::new());
            lines.push("-- Server roles".to_string());
            for role in &input.server_roles {
                lines.push(format!("CREATE SERVER ROLE {};", ms_ident(role)));
            }
        }

        let members: Vec<&(String, String)> = input
            .server_role_members
            .iter()
            .filter(|(_, member)| !skipped_login_names.contains(member.as_str()))
            .collect();
        if !members.is_empty() {
            lines.push(String::new());
            lines.push("-- Server role memberships".to_string());
            for (role, member) in members {
                let statement = format!(
                    "ALTER SERVER ROLE {} ADD MEMBER {};",
                    ms_ident(role),
                    ms_ident(member)
                );
                lines.push(if sa_names.contains(member.as_str()) {
                    comment_out(&statement)
                } else {
                    statement
                });
            }
        }

        // One statement per (grantee, target, state), like the database
        // permissions below. Server permissions can only be granted while
        // master is the current database.
        let mut grouped: BTreeMap<(String, MsServerPermissionTarget, char), BTreeSet<String>> =
            BTreeMap::new();
        for permission in &input.server_permissions {
            if is_mssql_system_login(&permission.grantee)
                || is_default_public_server_permission(permission)
            {
                continue;
            }
            // CREATE LOGIN already grants CONNECT SQL.
            if permission.target == MsServerPermissionTarget::Server
                && permission.permission == "CONNECT SQL"
                && permission.state == 'G'
            {
                continue;
            }
            grouped
                .entry((
                    permission.grantee.clone(),
                    permission.target.clone(),
                    permission.state,
                ))
                .or_default()
                .insert(permission.permission.clone());
        }
        if !grouped.is_empty() {
            lines.push(String::new());
            lines.push("-- Server permissions (run in [master])".to_string());
            for ((grantee, target, state), permissions) in grouped {
                let statement =
                    ms_server_permission_statement(state, &permissions, &target, &grantee);
                lines.push(if sa_names.contains(grantee.as_str()) {
                    comment_out(&statement)
                } else {
                    statement
                });
            }
        }
    }

    let database_note = source
        .database
        .as_ref()
        .map(|database| format!(" (run in {})", ms_ident(database)))
        .unwrap_or_default();
    let users: Vec<&MsUser> = input
        .users
        .iter()
        .filter(|user| !is_mssql_system_user(&user.name))
        .collect();
    if !users.is_empty() {
        lines.push(String::new());
        lines.push(format!("-- Database users{database_note}"));
        for user in users {
            lines.push(ms_user_statement(user, input.azure_sql_database));
        }
    }

    if !input.database_roles.is_empty() {
        lines.push(String::new());
        lines.push("-- Database roles".to_string());
        for role in &input.database_roles {
            lines.push(format!("CREATE ROLE {};", ms_ident(role)));
        }
    }

    let members: Vec<&(String, String)> = input
        .database_role_members
        .iter()
        .filter(|(_, member)| !is_mssql_system_user(member))
        .collect();
    if !members.is_empty() {
        lines.push(String::new());
        lines.push("-- Database role memberships".to_string());
        for (role, member) in members {
            lines.push(format!(
                "ALTER ROLE {} ADD MEMBER {};",
                ms_ident(role),
                ms_ident(member)
            ));
        }
    }

    // One statement per (grantee, target, state) listing every permission.
    let mut grouped: BTreeMap<(String, MsPermissionTarget, char), BTreeSet<String>> =
        BTreeMap::new();
    for permission in &input.permissions {
        if is_mssql_system_user(&permission.grantee) {
            continue;
        }
        // CREATE USER already grants CONNECT.
        if permission.target == MsPermissionTarget::Database
            && permission.permission == "CONNECT"
            && permission.state == 'G'
        {
            continue;
        }
        grouped
            .entry((
                permission.grantee.clone(),
                permission.target.clone(),
                permission.state,
            ))
            .or_default()
            .insert(permission.permission.clone());
    }
    if !grouped.is_empty() {
        lines.push(String::new());
        lines.push("-- Permissions".to_string());
        for ((grantee, target, state), permissions) in grouped {
            lines.push(ms_permission_statement(
                state,
                &permissions,
                &target,
                &grantee,
            ));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> CellValue {
        CellValue::String(v.to_string())
    }

    fn b(v: bool) -> CellValue {
        CellValue::Bool(v)
    }

    fn source(database: Option<&str>) -> ScriptSource {
        ScriptSource {
            server: "db.example:5432".into(),
            database: database.map(str::to_string),
            generated_at: "2026-12-03 10:00:00 UTC".into(),
        }
    }

    fn pg_role_row(bootstrap: bool, name: &str, login: bool) -> Vec<CellValue> {
        vec![
            b(bootstrap),
            s(name),
            b(bootstrap),
            b(true),
            b(false),
            b(false),
            b(login),
            b(false),
            b(false),
            CellValue::I64(-1),
            CellValue::Null,
        ]
    }

    #[test]
    fn pg_roles_skip_builtin_roles_and_read_every_attribute() {
        let rows = vec![
            pg_role_row(true, "postgres", true),
            pg_role_row(false, "pg_monitor", false),
            vec![
                b(false),
                s("app"),
                s("f"),
                s("t"),
                s("t"),
                s("t"),
                s("t"),
                s("t"),
                s("t"),
                CellValue::I64(5),
                s("2027-01-01 00:00:00+00"),
            ],
        ];
        let roles = parse_pg_roles(&rows);
        assert_eq!(roles.len(), 2);
        assert!(roles[0].bootstrap);
        let app = &roles[1];
        assert_eq!(
            pg_role_attributes(app),
            "LOGIN NOSUPERUSER CREATEDB CREATEROLE INHERIT REPLICATION BYPASSRLS CONNECTION LIMIT 5 VALID UNTIL '2027-01-01 00:00:00+00'"
        );
    }

    fn pg_input(hashes: Option<BTreeMap<String, String>>) -> PgScriptInput {
        PgScriptInput {
            roles: parse_pg_roles(&[
                pg_role_row(true, "postgres", true),
                pg_role_row(false, "app", true),
                pg_role_row(false, "readers", false),
            ]),
            password_hashes: hashes,
            memberships: parse_pg_memberships(&[
                vec![s("readers"), s("app"), b(false)],
                vec![s("pg_read_all_settings"), s("pg_monitor"), b(false)],
                vec![s("pg_read_all_data"), s("readers"), b(true)],
            ]),
            privileges: [
                parse_pg_database_privileges(
                    "shop",
                    &[
                        vec![s("app"), s("CONNECT"), b(false)],
                        vec![s("app"), s("TEMPORARY"), b(false)],
                    ],
                ),
                parse_pg_schema_privileges(&[vec![s("sales"), s("readers"), s("USAGE"), b(false)]]),
                parse_pg_object_privileges(&[
                    vec![
                        s("sales"),
                        s("orders"),
                        s("TABLE"),
                        s("readers"),
                        s("SELECT"),
                        b(false),
                    ],
                    vec![
                        s("sales"),
                        s("orders"),
                        s("TABLE"),
                        s("app"),
                        s("UPDATE"),
                        b(false),
                    ],
                    vec![
                        s("sales"),
                        s("orders"),
                        s("TABLE"),
                        s("app"),
                        s("INSERT"),
                        b(false),
                    ],
                    vec![
                        s("sales"),
                        s("orders"),
                        s("TABLE"),
                        s("app"),
                        s("DELETE"),
                        b(true),
                    ],
                    vec![
                        s("sales"),
                        s("order_id_seq"),
                        s("SEQUENCE"),
                        s("app"),
                        s("USAGE"),
                        b(false),
                    ],
                    vec![
                        s("sales"),
                        s("orders"),
                        s("TABLE"),
                        s("app"),
                        s("DROP TABLE x"),
                        b(false),
                    ],
                ]),
            ]
            .concat(),
            ..PgScriptInput::default()
        }
    }

    #[test]
    fn pg_script_with_readable_hashes_includes_them_and_no_placeholder() {
        let hashes = BTreeMap::from([
            (
                "app".to_string(),
                "SCRAM-SHA-256$4096:abc$def:ghi".to_string(),
            ),
            (
                "postgres".to_string(),
                "SCRAM-SHA-256$4096:root".to_string(),
            ),
        ]);
        let script = postgres_script(&source(Some("shop")), &pg_input(Some(hashes)));
        assert!(script.contains("-- WARNING: this script can contain password hashes"));
        assert!(script.contains("db.example:5432"));
        assert!(script.contains("2026-12-03 10:00:00 UTC"));
        assert!(script.contains(
            "CREATE ROLE \"app\" WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE INHERIT NOREPLICATION NOBYPASSRLS PASSWORD 'SCRAM-SHA-256$4096:abc$def:ghi';"
        ));
        assert!(!script.contains("<set a password>"));
        // The bootstrap superuser is commented out, hash and all.
        assert!(script.contains("-- CREATE ROLE \"postgres\" WITH LOGIN SUPERUSER"));
        assert!(
            !script
                .lines()
                .any(|l| l.starts_with("CREATE ROLE \"postgres\""))
        );
    }

    #[test]
    fn pg_script_without_hashes_leaves_a_placeholder_for_login_roles_only() {
        let script = postgres_script(&source(Some("shop")), &pg_input(None));
        assert!(script.contains("-- ALTER ROLE \"app\" PASSWORD '<set a password>';"));
        assert!(!script.contains("ALTER ROLE \"readers\" PASSWORD"));
        assert!(!script.contains(" PASSWORD 'SCRAM"));
        assert!(script.contains("only readable by a superuser"));
    }

    #[test]
    fn pg_script_renders_memberships_and_grouped_privileges() {
        let script = postgres_script(&source(Some("shop")), &pg_input(None));
        assert!(script.contains("GRANT \"readers\" TO \"app\";"));
        assert!(script.contains("GRANT \"pg_read_all_data\" TO \"readers\" WITH ADMIN OPTION;"));
        assert!(
            !script.contains("\"pg_monitor\""),
            "built-in wiring skipped"
        );
        assert!(script.contains("GRANT CONNECT, TEMPORARY ON DATABASE \"shop\" TO \"app\";"));
        assert!(script.contains("GRANT USAGE ON SCHEMA \"sales\" TO \"readers\";"));
        assert!(script.contains("GRANT SELECT ON TABLE \"sales\".\"orders\" TO \"readers\";"));
        assert!(script.contains("GRANT INSERT, UPDATE ON TABLE \"sales\".\"orders\" TO \"app\";"));
        assert!(
            script.contains(
                "GRANT DELETE ON TABLE \"sales\".\"orders\" TO \"app\" WITH GRANT OPTION;"
            )
        );
        assert!(script.contains("GRANT USAGE ON SEQUENCE \"sales\".\"order_id_seq\" TO \"app\";"));
        assert!(
            !script.contains("DROP TABLE x"),
            "unknown privilege text never pasted"
        );
        // Roles come before memberships, memberships before grants.
        let role = script.find("CREATE ROLE \"readers\"").unwrap();
        let member = script.find("GRANT \"readers\" TO \"app\"").unwrap();
        let grant = script.find("GRANT CONNECT").unwrap();
        assert!(role < member && member < grant);
    }

    #[test]
    fn pg_script_quotes_identifiers_and_notes_failed_sections() {
        let mut input = PgScriptInput {
            roles: parse_pg_roles(&[pg_role_row(false, "we\"ird", false)]),
            ..PgScriptInput::default()
        };
        input
            .failures
            .push(("schema privileges".into(), "permission\ndenied".into()));
        let script = postgres_script(&source(None), &input);
        assert!(script.contains("CREATE ROLE \"we\"\"ird\" WITH NOLOGIN"));
        assert!(script.contains("-- Could not read schema privileges: permission denied"));
    }

    fn my_entry(user: &str, host: &str, create: &str, grants: &[&str]) -> MyAccountScript {
        MyAccountScript {
            account: MyAccount {
                user: user.into(),
                host: host.into(),
                plugin: "mysql_native_password".into(),
                ..MyAccount::default()
            },
            create: Ok(Some(s(create))),
            grants: Ok(grants.iter().map(|g| g.to_string()).collect()),
        }
    }

    #[test]
    fn mysql_script_skips_system_accounts_and_comments_out_root() {
        let entries = vec![
            my_entry(
                "mysql.sys",
                "localhost",
                "CREATE USER `mysql.sys`@`localhost`",
                &["GRANT USAGE ON *.* TO `mysql.sys`@`localhost`"],
            ),
            my_entry(
                "root",
                "localhost",
                "CREATE USER `root`@`localhost` IDENTIFIED WITH 'mysql_native_password' AS '*ABC'",
                &["GRANT ALL PRIVILEGES ON *.* TO `root`@`localhost` WITH GRANT OPTION"],
            ),
            my_entry(
                "app",
                "%",
                "CREATE USER `app`@`%` IDENTIFIED WITH 'mysql_native_password' AS '*DEF' REQUIRE NONE",
                &[
                    "GRANT USAGE ON *.* TO `app`@`%`",
                    "GRANT SELECT, INSERT ON `shop`.* TO `app`@`%`",
                ],
            ),
        ];
        let script = mysql_script(&source(None), "MySQL", &entries);
        assert!(script.contains("-- Skipped system accounts: 'mysql.sys'@'localhost'"));
        assert!(!script.contains("CREATE USER `mysql.sys`"));
        assert!(script.contains(
            "-- CREATE USER `root`@`localhost` IDENTIFIED WITH 'mysql_native_password' AS '*ABC';"
        ));
        assert!(
            script.contains(
                "-- GRANT ALL PRIVILEGES ON *.* TO `root`@`localhost` WITH GRANT OPTION;"
            )
        );
        assert!(script.contains(
            "\nCREATE USER `app`@`%` IDENTIFIED WITH 'mysql_native_password' AS '*DEF' REQUIRE NONE;"
        ));
        assert!(script.contains("\nGRANT SELECT, INSERT ON `shop`.* TO `app`@`%`;"));
        assert!(script.contains("-- WARNING: this script can contain password hashes"));
    }

    #[test]
    fn mysql_script_creates_accounts_with_default_roles_last_and_grants_after_all_creates() {
        let entries = vec![
            my_entry(
                "alice",
                "%",
                "CREATE USER `alice`@`%` DEFAULT ROLE `reader`@`%`",
                &["GRANT `reader`@`%` TO `alice`@`%`"],
            ),
            my_entry(
                "reader",
                "%",
                "CREATE USER `reader`@`%` ACCOUNT LOCK",
                &["GRANT SELECT ON `shop`.* TO `reader`@`%`"],
            ),
        ];
        let script = mysql_script(&source(None), "MySQL", &entries);
        let reader = script.find("CREATE USER `reader`").unwrap();
        let alice = script.find("CREATE USER `alice`").unwrap();
        let grant = script.find("GRANT `reader`@`%` TO `alice`@`%`;").unwrap();
        assert!(reader < alice, "{script}");
        assert!(alice < grant, "{script}");
    }

    #[test]
    fn mysql_binary_hash_is_rebuilt_as_hex_and_errors_become_comments() {
        let mut binary = my_entry("app", "%", "", &[]);
        binary.account.plugin = "caching_sha2_password".into();
        binary.account.hash_hex = "2441243030350A".into();
        binary.create = Ok(Some(CellValue::Bytes(vec![0, 1, 2])));
        let mut broken = my_entry("bob", "10.%", "", &[]);
        broken.create = Err("Access denied".into());
        broken.grants = Err("Access denied".into());
        let script = mysql_script(&source(None), "MySQL", &[binary, broken]);
        assert!(script.contains(
            "CREATE USER 'app'@'%' IDENTIFIED WITH 'caching_sha2_password' AS 0x2441243030350A;"
        ));
        assert!(
            script
                .contains("-- 'bob'@'10.%': could not read the account definition: Access denied")
        );
        assert!(script.contains("-- 'bob'@'10.%': could not read grants: Access denied"));
    }

    #[test]
    fn mariadb_roles_are_created_as_roles_before_users() {
        let mut role = my_entry(
            "analyst",
            "",
            "",
            &["GRANT SELECT ON `shop`.* TO `analyst`"],
        );
        role.account.is_role = true;
        role.create = Err("not a user".into());
        let user = my_entry(
            "app",
            "%",
            "CREATE USER `app`@`%` IDENTIFIED BY PASSWORD '*DEF'",
            &["GRANT `analyst` TO `app`@`%`"],
        );
        let script = mysql_script(&source(None), "MariaDB", &[user, role]);
        let create_role = script.find("CREATE ROLE 'analyst';").unwrap();
        let create_user = script.find("CREATE USER `app`").unwrap();
        assert!(create_role < create_user);
        assert!(script.contains("GRANT SELECT ON `shop`.* TO `analyst`;"));
        assert_eq!(
            show_grants_for_sql("analyst", "", true),
            "SHOW GRANTS FOR 'analyst'"
        );
        assert_eq!(
            show_grants_for_sql("app", "%", false),
            "SHOW GRANTS FOR 'app'@'%'"
        );
    }

    #[test]
    fn mysql_accounts_parse_role_and_lock_flags() {
        let accounts = parse_my_accounts(&[vec![s("r"), s(""), s(""), s(""), s("N"), s("Y")]]);
        assert!(accounts[0].is_role);
        assert!(!accounts[0].locked);
        assert!(is_mysql_system_account("mariadb.sys"));
        assert!(!is_mysql_system_account("root"));
    }

    #[test]
    fn mysql_script_counts_skipped_anonymous_accounts_in_the_header() {
        let entries = vec![
            my_entry("", "localhost", "CREATE USER ``@`localhost`", &[]),
            my_entry("", "%", "CREATE USER ``@`%`", &[]),
            my_entry("app", "%", "CREATE USER `app`@`%`", &[]),
        ];
        let script = mysql_script(&source(None), "MySQL", &entries);
        assert!(
            script.contains("-- 2 anonymous accounts skipped (''@host)."),
            "{script}"
        );
        assert!(!script.contains("CREATE USER ``"));
        let one = mysql_script(&source(None), "MySQL", &entries[1..]);
        assert!(one.contains("-- 1 anonymous account skipped (''@host)."));
        let none = mysql_script(&source(None), "MySQL", &entries[2..]);
        assert!(!none.contains("anonymous"));
    }

    // -- PostgreSQL routines and role settings -----------------------------

    fn routine_row(
        name: &str,
        args: &str,
        kind: &str,
        public_execute: bool,
        grantee: Option<&str>,
        grantable: bool,
    ) -> Vec<CellValue> {
        vec![
            s("sales"),
            s(name),
            s(args),
            s(kind),
            b(public_execute),
            grantee.map(s).unwrap_or(CellValue::Null),
            if grantee.is_some() {
                b(grantable)
            } else {
                CellValue::Null
            },
        ]
    }

    #[test]
    fn pg_routine_grants_skip_default_public_and_script_public_revokes() {
        let (grants, revokes) = parse_pg_routine_privileges(&[
            // Default PUBLIC EXECUTE plus an explicit grant: only the grant.
            routine_row(
                "total",
                "integer, text",
                "FUNCTION",
                true,
                Some("app"),
                false,
            ),
            // PUBLIC revoked, granted to two roles.
            routine_row("close_day", "date", "PROCEDURE", false, Some("app"), true),
            routine_row(
                "close_day",
                "date",
                "PROCEDURE",
                false,
                Some("readers"),
                false,
            ),
            // PUBLIC revoked, nobody else granted.
            routine_row("secret", "", "FUNCTION", false, None, false),
            // An argument list that does not look like one is dropped.
            routine_row(
                "evil",
                "int); DROP TABLE x; --",
                "FUNCTION",
                false,
                None,
                false,
            ),
        ]);
        assert_eq!(grants.len(), 3);
        assert_eq!(revokes.len(), 2, "close_day and secret, each once");
        let mut input = pg_input(None);
        input.privileges.extend(grants);
        input.public_revokes = revokes;
        let script = postgres_script(&source(Some("shop")), &input);
        assert!(
            script.contains(
                "GRANT EXECUTE ON FUNCTION \"sales\".\"total\"(integer, text) TO \"app\";"
            )
        );
        assert!(script.contains(
            "GRANT EXECUTE ON PROCEDURE \"sales\".\"close_day\"(date) TO \"app\" WITH GRANT OPTION;"
        ));
        assert!(
            script.contains(
                "GRANT EXECUTE ON PROCEDURE \"sales\".\"close_day\"(date) TO \"readers\";"
            )
        );
        assert!(
            script
                .contains("REVOKE EXECUTE ON PROCEDURE \"sales\".\"close_day\"(date) FROM PUBLIC;")
        );
        assert!(script.contains("REVOKE EXECUTE ON FUNCTION \"sales\".\"secret\"() FROM PUBLIC;"));
        assert!(!script.contains("\"total\"(integer, text) FROM PUBLIC"));
        assert!(!script.contains("TO PUBLIC"));
        assert!(!script.contains("evil"));
    }

    #[test]
    fn pg_public_revokes_alone_still_get_a_privileges_section() {
        let (_, revokes) = parse_pg_routine_privileges(&[routine_row(
            "secret", "", "FUNCTION", false, None, false,
        )]);
        let input = PgScriptInput {
            roles: parse_pg_roles(&[pg_role_row(false, "app", true)]),
            public_revokes: revokes,
            ..PgScriptInput::default()
        };
        let script = postgres_script(&source(Some("shop")), &input);
        assert!(script.contains("-- Privileges in database shop"));
        assert!(script.contains("REVOKE EXECUTE ON FUNCTION \"sales\".\"secret\"() FROM PUBLIC;"));
    }

    #[test]
    fn pg_role_settings_render_per_role_and_per_database() {
        let settings = parse_pg_role_settings(&[
            vec![s("app"), CellValue::Null, s("statement_timeout=30s")],
            vec![
                s("app"),
                s("shop"),
                s("search_path=\"$user\", sales, \"Odd \"\"Name\"\"\""),
            ],
            vec![s("app"), CellValue::Null, s("application_name=it's me")],
            vec![s("postgres"), CellValue::Null, s("work_mem=64MB")],
            vec![s("ghost"), CellValue::Null, s("work_mem=1MB")],
            vec![s("app"), CellValue::Null, s("bad name; DROP=1")],
            vec![s("app"), CellValue::Null, s("no_equals_sign")],
        ]);
        assert_eq!(settings.len(), 5);
        let mut input = pg_input(None);
        input.role_settings = settings;
        let script = postgres_script(&source(Some("shop")), &input);
        assert!(script.contains("-- Role settings"));
        assert!(script.contains("ALTER ROLE \"app\" SET statement_timeout = '30s';"));
        assert!(script.contains(
            "ALTER ROLE \"app\" IN DATABASE \"shop\" SET search_path = '$user', 'sales', 'Odd \"Name\"';"
        ));
        assert!(script.contains("ALTER ROLE \"app\" SET application_name = 'it''s me';"));
        // The bootstrap superuser's settings are commented out like the role.
        assert!(script.contains("-- ALTER ROLE \"postgres\" SET work_mem = '64MB';"));
        // A role that is not in the script gets no settings.
        assert!(!script.contains("ghost"));
        assert!(!script.contains("DROP=1"));
        // Settings come after the roles and before memberships.
        let create = script.find("CREATE ROLE \"app\"").unwrap();
        let setting = script
            .find("ALTER ROLE \"app\" SET statement_timeout")
            .unwrap();
        let member = script.find("-- Role memberships").unwrap();
        assert!(create < setting && setting < member);
    }

    // -- SQL Server ---------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn login_row(
        name: &str,
        kind: &str,
        disabled: bool,
        database: Option<&str>,
        hash: Option<&str>,
        sid: &str,
        policy: bool,
        expiration: bool,
    ) -> Vec<CellValue> {
        vec![
            s(name),
            s(kind),
            b(disabled),
            database.map(s).unwrap_or(CellValue::Null),
            s("us_english"),
            hash.map(s).unwrap_or(CellValue::Null),
            s(sid),
            if kind == "S" {
                b(policy)
            } else {
                CellValue::Null
            },
            if kind == "S" {
                b(expiration)
            } else {
                CellValue::Null
            },
        ]
    }

    fn ms_source() -> ScriptSource {
        ScriptSource {
            server: "sql.example:1433".into(),
            database: Some("Shop".into()),
            generated_at: "2026-12-03 10:00:00 UTC".into(),
        }
    }

    /// `sys.server_permissions` rows:
    /// class, state, permission, grantee, target, target_type.
    fn ms_server_permission_rows() -> Vec<Vec<CellValue>> {
        let row = |class: i64,
                   state: &str,
                   permission: &str,
                   grantee: &str,
                   target: Option<(&str, &str)>| {
            vec![
                CellValue::I64(class),
                s(state),
                s(permission),
                s(grantee),
                target.map_or(CellValue::Null, |(name, _)| s(name)),
                target.map_or(CellValue::Null, |(_, kind)| s(kind)),
            ]
        };
        vec![
            // CREATE LOGIN grants these; never scripted.
            row(100, "G", "CONNECT SQL", "app", None),
            row(100, "G", "CONNECT SQL", "CORP\\alice", None),
            // Server-wide grants, grouped per grantee and state.
            row(100, "G", "VIEW SERVER STATE", "app", None),
            row(100, "G", "VIEW ANY DEFINITION", "app", None),
            row(100, "W", "ALTER TRACE", "CORP\\alice", None),
            row(100, "D", "CONNECT SQL", "old_app", None),
            row(100, "G", "VIEW SERVER STATE", "monitoring", None),
            // Endpoint, login and server-role targets.
            row(105, "G", "CONNECT", "app", Some(("TSQL Default TCP", ""))),
            row(101, "G", "IMPERSONATE", "app", Some(("old_app", "S"))),
            row(
                101,
                "G",
                "CONTROL",
                "CORP\\alice",
                Some(("monitoring", "R")),
            ),
            // public's defaults are left out; its other grants are kept.
            row(100, "G", "VIEW ANY DATABASE", "public", None),
            row(
                105,
                "G",
                "CONNECT",
                "public",
                Some(("TSQL Named Pipes", "")),
            ),
            row(100, "G", "VIEW ANY ERROR LOG", "public", None),
            // Built-in logins are skipped; sa is commented out.
            row(
                100,
                "G",
                "VIEW SERVER STATE",
                "##MS_PolicyTsqlExecutionLogin##",
                None,
            ),
            row(
                100,
                "G",
                "ALTER ANY EVENT SESSION",
                "NT SERVICE\\SQLWriter",
                None,
            ),
            row(100, "G", "VIEW SERVER STATE", "sa", None),
            // Junk is refused rather than pasted.
            row(100, "G", "VIEW SERVER STATE; DROP", "app", None),
            row(100, "X", "ALTER TRACE", "app", None),
            row(108, "G", "CONNECT", "app", Some(("ag1", ""))),
            row(105, "G", "CONNECT", "app", None),
        ]
    }

    fn ms_input() -> MsScriptInput {
        MsScriptInput {
            azure_sql_database: false,
            logins: parse_ms_logins(&[
                login_row(
                    "sa",
                    "S",
                    false,
                    Some("master"),
                    Some("0x0200AA"),
                    "0x01",
                    true,
                    false,
                ),
                login_row(
                    "app",
                    "S",
                    false,
                    Some("Shop"),
                    Some("0x0200ABCDEF"),
                    "0x1234",
                    true,
                    false,
                ),
                login_row(
                    "old_app",
                    "S",
                    true,
                    None,
                    Some("0x0200FF"),
                    "0x5678",
                    false,
                    false,
                ),
                login_row(
                    "CORP\\alice",
                    "U",
                    false,
                    Some("Shop"),
                    None,
                    "0x0105",
                    false,
                    false,
                ),
                login_row("CORP\\Sales", "G", true, None, None, "0x0106", false, false),
                login_row(
                    "##MS_PolicyTsqlExecutionLogin##",
                    "S",
                    true,
                    None,
                    None,
                    "0x99",
                    false,
                    false,
                ),
                login_row(
                    "NT SERVICE\\SQLWriter",
                    "U",
                    false,
                    None,
                    None,
                    "0x0106AA",
                    false,
                    false,
                ),
                login_row(
                    "NT AUTHORITY\\SYSTEM",
                    "U",
                    false,
                    None,
                    None,
                    "0x010100",
                    false,
                    false,
                ),
            ]),
            server_roles: parse_ms_names(&[vec![s("monitoring")]]),
            server_role_members: parse_ms_memberships(&[
                vec![s("sysadmin"), s("sa")],
                vec![s("sysadmin"), s("NT SERVICE\\SQLWriter")],
                vec![s("monitoring"), s("app")],
                vec![s("dbcreator"), s("CORP\\alice")],
            ]),
            server_permissions: parse_ms_server_permissions(&ms_server_permission_rows()),
            users: parse_ms_users(&[
                vec![s("dbo"), s("S"), s("INSTANCE"), s("sa"), s("dbo")],
                vec![s("guest"), s("S"), s("NONE"), CellValue::Null, s("guest")],
                vec![s("app"), s("S"), s("INSTANCE"), s("app"), s("sales")],
                vec![s("alice"), s("U"), s("WINDOWS"), s("CORP\\alice"), s("dbo")],
                vec![s("robot"), s("S"), s("NONE"), CellValue::Null, s("dbo")],
                vec![s("lost"), s("S"), s("INSTANCE"), CellValue::Null, s("dbo")],
                vec![
                    s("ext"),
                    s("E"),
                    s("EXTERNAL"),
                    CellValue::Null,
                    CellValue::Null,
                ],
            ]),
            database_roles: parse_ms_names(&[vec![s("reporting")]]),
            database_role_members: parse_ms_memberships(&[
                vec![s("db_owner"), s("dbo")],
                vec![s("reporting"), s("alice")],
                vec![s("db_datareader"), s("app")],
            ]),
            permissions: parse_ms_permissions(&[
                // class, state, permission, grantee, schema, object, column
                vec![
                    CellValue::I64(0),
                    s("G"),
                    s("CONNECT"),
                    s("app"),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(0),
                    s("G"),
                    s("VIEW DEFINITION"),
                    s("reporting"),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(0),
                    s("D"),
                    s("CONNECT"),
                    s("robot"),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(3),
                    s("G"),
                    s("SELECT"),
                    s("reporting"),
                    s("sales"),
                    CellValue::Null,
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(1),
                    s("G"),
                    s("SELECT"),
                    s("app"),
                    s("sales"),
                    s("Orders"),
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(1),
                    s("G"),
                    s("INSERT"),
                    s("app"),
                    s("sales"),
                    s("Orders"),
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(1),
                    s("W"),
                    s("EXECUTE"),
                    s("app"),
                    s("sales"),
                    s("close_day"),
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(1),
                    s("D"),
                    s("SELECT"),
                    s("alice"),
                    s("sales"),
                    s("Orders"),
                    s("Card]No"),
                ],
                vec![
                    CellValue::I64(1),
                    s("G"),
                    s("SELECT"),
                    s("guest"),
                    s("sales"),
                    s("Orders"),
                    CellValue::Null,
                ],
                vec![
                    CellValue::I64(1),
                    s("G"),
                    s("SELECT; DROP"),
                    s("app"),
                    s("sales"),
                    s("Orders"),
                    CellValue::Null,
                ],
            ]),
            failures: Vec::new(),
        }
    }

    #[test]
    fn mssql_logins_keep_hash_and_sid_and_skip_built_in_ones() {
        let script = mssql_script(&ms_source(), &ms_input());
        assert!(script.contains("-- WARNING: this script can contain password hashes"));
        assert!(script.contains("sql.example:1433"));
        assert!(script.contains(
            "CREATE LOGIN [app] WITH PASSWORD = 0x0200ABCDEF HASHED, SID = 0x1234, DEFAULT_DATABASE = [Shop], DEFAULT_LANGUAGE = [us_english], CHECK_POLICY = ON, CHECK_EXPIRATION = OFF;"
        ));
        assert!(script.contains(
            "CREATE LOGIN [old_app] WITH PASSWORD = 0x0200FF HASHED, SID = 0x5678, DEFAULT_LANGUAGE = [us_english], CHECK_POLICY = OFF, CHECK_EXPIRATION = OFF;\nALTER LOGIN [old_app] DISABLE;"
        ));
        assert!(script.contains(
            "CREATE LOGIN [CORP\\alice] FROM WINDOWS WITH DEFAULT_DATABASE = [Shop], DEFAULT_LANGUAGE = [us_english];"
        ));
        assert!(script.contains("CREATE LOGIN [CORP\\Sales] FROM WINDOWS WITH DEFAULT_LANGUAGE = [us_english];\nALTER LOGIN [CORP\\Sales] DISABLE;"));
        // Built-in logins are counted, not scripted.
        assert!(script.contains("-- 3 built-in logins skipped"), "{script}");
        assert!(!script.contains("CREATE LOGIN [##MS_"));
        assert!(!script.contains("[NT SERVICE\\SQLWriter]"));
        assert!(!script.contains("[NT AUTHORITY\\SYSTEM]"));
        // sa is commented out, with its server role membership.
        assert!(script.contains("-- CREATE LOGIN [sa] WITH PASSWORD = 0x0200AA HASHED"));
        assert!(!script.lines().any(|l| l.starts_with("CREATE LOGIN [sa]")));
        assert!(script.contains("-- ALTER SERVER ROLE [sysadmin] ADD MEMBER [sa];"));
        // Server roles and memberships.
        assert!(script.contains("CREATE SERVER ROLE [monitoring];"));
        assert!(script.contains("\nALTER SERVER ROLE [monitoring] ADD MEMBER [app];"));
        assert!(script.contains("\nALTER SERVER ROLE [dbcreator] ADD MEMBER [CORP\\alice];"));
        let login = script.find("CREATE LOGIN [app]").unwrap();
        let role = script.find("CREATE SERVER ROLE [monitoring]").unwrap();
        let member = script.find("ADD MEMBER [app];").unwrap();
        assert!(login < role && role < member);
    }

    #[test]
    fn mssql_unreadable_hash_becomes_a_commented_placeholder() {
        let mut input = ms_input();
        input.logins = parse_ms_logins(&[login_row(
            "app",
            "S",
            false,
            Some("Shop"),
            None,
            "0x1234",
            true,
            true,
        )]);
        let script = mssql_script(&ms_source(), &input);
        assert!(script.contains("Password hashes need CONTROL SERVER"));
        assert!(script.contains(
            "-- CREATE LOGIN [app] WITH PASSWORD = N'<set a password>', SID = 0x1234, DEFAULT_DATABASE = [Shop], DEFAULT_LANGUAGE = [us_english], CHECK_POLICY = ON, CHECK_EXPIRATION = ON;"
        ));
        assert!(!script.lines().any(|l| l.starts_with("CREATE LOGIN [app]")));
    }

    #[test]
    fn mssql_hash_cells_accept_bytes_and_refuse_junk() {
        assert_eq!(
            hex_literal(Some(&CellValue::Bytes(vec![0x02, 0x00, 0xab]))),
            Some("0x0200AB".to_string())
        );
        assert_eq!(
            hex_literal(Some(&s("0x0200ab"))),
            Some("0x0200AB".to_string())
        );
        assert_eq!(hex_literal(Some(&s("0x02; DROP"))), None);
        assert_eq!(hex_literal(Some(&s("plain"))), None);
        assert_eq!(hex_literal(Some(&CellValue::Null)), None);
    }

    #[test]
    fn mssql_database_users_roles_and_permissions() {
        let script = mssql_script(&ms_source(), &ms_input());
        assert!(script.contains("-- Database users (run in [Shop])"));
        assert!(
            script.contains("CREATE USER [app] FOR LOGIN [app] WITH DEFAULT_SCHEMA = [sales];")
        );
        assert!(script.contains("CREATE USER [alice] FOR LOGIN [CORP\\alice];"));
        assert!(script.contains("CREATE USER [robot] WITHOUT LOGIN;"));
        assert!(script.contains("CREATE USER [ext] FROM EXTERNAL PROVIDER;"));
        assert!(script.contains("-- lost: orphaned user"));
        assert!(script.contains("-- CREATE USER [lost] FOR LOGIN [lost];"));
        // System users are skipped everywhere.
        assert!(!script.contains("CREATE USER [dbo]"));
        assert!(!script.contains("CREATE USER [guest]"));
        assert!(!script.contains("ADD MEMBER [dbo]"));
        assert!(!script.contains("TO [guest]"));
        // Roles and memberships.
        assert!(script.contains("CREATE ROLE [reporting];"));
        assert!(script.contains("ALTER ROLE [reporting] ADD MEMBER [alice];"));
        assert!(script.contains("ALTER ROLE [db_datareader] ADD MEMBER [app];"));
        // Permissions: grouped, GRANT/DENY, WITH GRANT OPTION, columns.
        assert!(
            !script.contains("GRANT CONNECT TO [app]"),
            "implied by CREATE USER"
        );
        assert!(script.contains("DENY CONNECT TO [robot];"));
        assert!(script.contains("GRANT VIEW DEFINITION TO [reporting];"));
        assert!(script.contains("GRANT SELECT ON SCHEMA::[sales] TO [reporting];"));
        assert!(script.contains("GRANT INSERT, SELECT ON OBJECT::[sales].[Orders] TO [app];"));
        assert!(
            script.contains(
                "GRANT EXECUTE ON OBJECT::[sales].[close_day] TO [app] WITH GRANT OPTION;"
            )
        );
        assert!(
            script.contains("DENY SELECT ON OBJECT::[sales].[Orders] ([Card]]No]) TO [alice];")
        );
        assert!(
            !script.contains("DROP"),
            "unknown permission text never pasted"
        );
        // Users before roles, roles before memberships, memberships before permissions.
        let user = script.find("CREATE USER [app]").unwrap();
        let role = script.find("CREATE ROLE [reporting]").unwrap();
        let member = script.find("ALTER ROLE [reporting] ADD MEMBER").unwrap();
        let grant = script.find("-- Permissions").unwrap();
        assert!(user < role && role < member && member < grant);
    }

    #[test]
    fn mssql_azure_sql_database_scripts_contained_users_without_logins() {
        let mut input = ms_input();
        input.azure_sql_database = true;
        input.logins.clear();
        input.server_roles.clear();
        input.server_role_members.clear();
        input.users = parse_ms_users(&[
            vec![s("dbo"), s("S"), s("INSTANCE"), CellValue::Null, s("dbo")],
            vec![s("app"), s("S"), s("DATABASE"), CellValue::Null, s("sales")],
            vec![
                s("mapped"),
                s("S"),
                s("INSTANCE"),
                CellValue::Null,
                s("dbo"),
            ],
            vec![
                s("ext"),
                s("E"),
                s("EXTERNAL"),
                CellValue::Null,
                CellValue::Null,
            ],
        ]);
        let script = mssql_script(&ms_source(), &input);
        assert!(
            script.contains("-- Azure SQL Database: server logins live in the master database")
        );
        assert!(!script.contains("-- Logins"));
        assert!(!script.contains("CREATE LOGIN"));
        assert!(!script.contains("SERVER ROLE"));
        assert!(script.contains(
            "-- CREATE USER [app] WITH PASSWORD = N'<set a password>', DEFAULT_SCHEMA = [sales];"
        ));
        assert!(script.contains("-- mapped: mapped to a login in master"));
        assert!(script.contains("-- CREATE USER [mapped] FOR LOGIN [mapped];"));
        assert!(script.contains("\nCREATE USER [ext] FROM EXTERNAL PROVIDER;"));
        assert!(script.contains("GRANT INSERT, SELECT ON OBJECT::[sales].[Orders] TO [app];"));
        assert!(
            !mssql_users_query(true).contains("server_principals"),
            "Azure SQL Database cannot read server logins"
        );
        assert!(mssql_users_query(false).contains("server_principals"));
    }

    #[test]
    fn mssql_server_permissions_are_scripted_from_sys_server_permissions() {
        let parsed = parse_ms_server_permissions(&ms_server_permission_rows());
        // Bad names, unknown states and classes, and missing targets are dropped.
        assert_eq!(parsed.len(), 16);
        assert!(!parsed.iter().any(|p| p.permission.contains(';')));

        let script = mssql_script(&ms_source(), &ms_input());
        assert!(
            script.contains("-- Server permissions (run in [master])"),
            "{script}"
        );
        assert!(
            !script.contains("GRANT CONNECT SQL"),
            "implied by CREATE LOGIN"
        );
        assert!(script.contains("\nGRANT VIEW ANY DEFINITION, VIEW SERVER STATE TO [app];"));
        assert!(script.contains("\nGRANT ALTER TRACE TO [CORP\\alice] WITH GRANT OPTION;"));
        assert!(script.contains("\nDENY CONNECT SQL TO [old_app];"));
        assert!(script.contains("\nGRANT VIEW SERVER STATE TO [monitoring];"));
        assert!(script.contains("\nGRANT CONNECT ON ENDPOINT::[TSQL Default TCP] TO [app];"));
        assert!(script.contains("\nGRANT IMPERSONATE ON LOGIN::[old_app] TO [app];"));
        assert!(script.contains("\nGRANT CONTROL ON SERVER ROLE::[monitoring] TO [CORP\\alice];"));
        assert!(script.contains("\nGRANT VIEW ANY ERROR LOG TO [public];"));
        assert!(!script.contains("VIEW ANY DATABASE"));
        assert!(!script.contains("TSQL Named Pipes"));
        assert!(!script.contains("TO [##MS_"));
        assert!(!script.contains("TO [NT SERVICE\\SQLWriter]"));
        assert!(script.contains("\n-- GRANT VIEW SERVER STATE TO [sa];"));
        assert!(
            !script
                .lines()
                .any(|l| l.starts_with("GRANT VIEW SERVER STATE TO [sa]"))
        );
        assert!(!script.contains("ag1"));
        // After the logins and roles they name, before the database part.
        let role = script.find("CREATE SERVER ROLE [monitoring]").unwrap();
        let section = script.find("-- Server permissions").unwrap();
        let users = script.find("-- Database users").unwrap();
        assert!(role < section && section < users);

        // Azure SQL Database has no server permissions to script.
        let mut azure = ms_input();
        azure.azure_sql_database = true;
        let script = mssql_script(&ms_source(), &azure);
        assert!(!script.contains("-- Server permissions"));
        assert!(!script.contains("VIEW SERVER STATE"));
        assert!(mssql_server_permissions_query().contains("sys.server_permissions"));
    }

    #[test]
    fn mssql_skip_lists() {
        assert!(is_mssql_system_login("##MS_PolicyEventProcessingLogin##"));
        assert!(is_mssql_system_login("NT SERVICE\\MSSQLSERVER"));
        assert!(is_mssql_system_login("nt authority\\system"));
        assert!(!is_mssql_system_login("CORP\\alice"));
        assert!(!is_mssql_system_login("sa"));
        for user in ["dbo", "guest", "INFORMATION_SCHEMA", "sys", "SYS"] {
            assert!(is_mssql_system_user(user), "{user}");
        }
        assert!(!is_mssql_system_user("app"));
    }

    #[test]
    fn mssql_renamed_sa_is_recognised_by_its_sid() {
        let mut input = ms_input();
        input.logins = parse_ms_logins(&[login_row(
            "renamed_admin",
            "S",
            true,
            Some("master"),
            Some("0x0200AA"),
            "0x01",
            true,
            false,
        )]);
        let script = mssql_script(&ms_source(), &input);
        assert!(script.contains("-- CREATE LOGIN [renamed_admin]"));
        assert!(script.contains("-- ALTER LOGIN [renamed_admin] DISABLE;"));
        assert!(!script.lines().any(|l| l.starts_with("CREATE LOGIN")));
    }
}

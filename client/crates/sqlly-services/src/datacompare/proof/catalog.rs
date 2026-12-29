//! Reading tables, columns, keys, constraints, indexes and sequence positions
//! from each engine's own catalog, in one shape for all of them.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_core::CellValue;

use super::canon::cell_text;
use super::plan::{LeftOut, LeftOutReason, TableName};
use super::types::{ColumnType, Dialect, TypeClass};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub ty: ColumnType,
    pub nullable: bool,
    /// Computed by the server from other columns.
    pub generated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub name: TableName,
    pub columns: Vec<Column>,
    pub primary_key: Option<Vec<String>>,
    pub unique_keys: Vec<Vec<String>>,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Catalog {
    pub tables: Vec<Table>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ObjectKind {
    PrimaryKey,
    Unique,
    ForeignKey,
    Check,
    Index,
}

/// A key, constraint or index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableObject {
    pub table: TableName,
    pub kind: ObjectKind,
    pub name: String,
    pub columns: Vec<String>,
    /// Referenced table and columns of a foreign key.
    pub references: Option<(TableName, Vec<String>)>,
    /// Covers an expression or only part of the table, so the column list
    /// alone does not describe it.
    pub special: bool,
}

/// An automatic number and where it stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sequence {
    pub table: TableName,
    pub column: String,
    /// The next value the server will hand out, if it could be read.
    pub next: Option<i128>,
    pub increment: i128,
    /// PostgreSQL: the sequence to ask for its own position.
    pub sequence: Option<TableName>,
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

const ORACLE_USERS: &str = "oracle_maintained = 'N'";
/// `all_users` says who belongs to Oracle only since 12.1.
const ORACLE_11_USERS: &str = "username NOT IN ('ANONYMOUS', 'APPQOSSYS', 'CTXSYS', 'DBSNMP', 'DIP', 'EXFSYS', 'FLOWS_FILES', 'LBACSYS', 'MDDATA', 'MDSYS', 'MGMT_VIEW', 'OLAPSYS', 'ORACLE_OCM', 'ORDDATA', 'ORDPLUGINS', 'ORDSYS', 'OUTLN', 'OWBSYS', 'OWBSYS_AUDIT', 'SI_INFORMTN_SCHEMA', 'SPATIAL_CSW_ADMIN_USR', 'SPATIAL_WFS_ADMIN_USR', 'SYS', 'SYSMAN', 'SYSTEM', 'WMSYS', 'XDB', 'XS$NULL')";
const ORACLE_COLUMNS: &str = "(c.hidden_column = 'NO' OR c.user_generated = 'YES')";
const ORACLE_11_COLUMNS: &str = "c.hidden_column = 'NO'";

/// The same statement for an Oracle that does not know the newer catalog
/// columns; it has no invisible columns either. `None` when nothing differs.
pub fn for_older_oracle(sql: &str) -> Option<String> {
    let older = sql
        .replace(ORACLE_USERS, ORACLE_11_USERS)
        .replace(ORACLE_COLUMNS, ORACLE_11_COLUMNS);
    (older != sql).then_some(older)
}

/// `column IN (…)`, or the engine's rule for "every user schema".
fn schema_filter(dialect: Dialect, column: &str, schemas: &[String]) -> String {
    if !schemas.is_empty() {
        let list: Vec<String> = schemas
            .iter()
            .map(|s| {
                match dialect {
                    Dialect::MySql => my_text(s),
                    // Without the N the server first turns the name into the
                    // code page of the database, and another alphabet is lost.
                    Dialect::SqlServer => format!("N{}", literal(s)),
                    _ => literal(s),
                }
            })
            .collect();
        return format!("{column} IN ({})", list.join(", "));
    }
    match dialect {
        // Change tables of the server's own change capture; a schema that is
        // only called cdc holds the user's data.
        Dialect::SqlServer => format!(
            "{column} NOT IN ('sys', 'INFORMATION_SCHEMA') AND NOT ({column} = 'cdc' AND EXISTS (SELECT 1 FROM sys.databases d WHERE d.database_id = DB_ID() AND d.is_cdc_enabled = 1))"
        ),
        Dialect::Postgres => {
            format!("{column} <> 'information_schema' AND {column} !~ '^(pg_|crdb_internal)'")
        }
        Dialect::MySql => format!("{column} = DATABASE()"),
        Dialect::Oracle => {
            format!("{column} IN (SELECT username FROM all_users WHERE {ORACLE_USERS})")
        }
        Dialect::Sqlite => "1 = 1".to_string(),
    }
}

/// Schema, table, column, type, length, precision, scale, nullable, generated.
pub fn columns_sql(dialect: Dialect, schemas: &[String]) -> String {
    match dialect {
        Dialect::SqlServer => format!(
            "SELECT s.name, t.name, c.name, CASE WHEN c.system_type_id = 240 AND c.user_type_id > 255 THEN 'clr type' WHEN c.user_type_id = 255 THEN 'vector' ELSE COALESCE(TYPE_NAME(c.system_type_id), TYPE_NAME(c.user_type_id)) END, CASE WHEN c.max_length = -1 THEN -1 WHEN TYPE_NAME(c.system_type_id) IN ('nchar', 'nvarchar') THEN c.max_length / 2 ELSE c.max_length END, c.precision, c.scale, CONVERT(int, c.is_nullable), CONVERT(int, c.is_computed) FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id JOIN sys.columns c ON c.object_id = t.object_id WHERE t.is_ms_shipped = 0 AND {} ORDER BY s.name, t.name, c.column_id",
            schema_filter(dialect, "s.name", schemas)
        ),
        Dialect::Postgres => format!(
            "SELECT nspname, relname, attname, CASE WHEN typtype = 'e' THEN 'enum' WHEN typtype = 'c' THEN 'composite' WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_type e WHERE e.oid = q.typelem AND e.typtype = 'e') THEN 'enum[]' ELSE format_type(base, NULL) END, CASE WHEN base IN (1042, 1043) AND mod > 4 THEN mod - 4 END, CASE WHEN base = 1700 AND mod > 4 THEN ((mod - 4) >> 16) & 65535 END, CASE WHEN base = 1700 AND mod > 4 THEN (((mod - 4) & 2047) # 1024) - 1024 END, CASE WHEN attnotnull THEN 0 ELSE 1 END, generated FROM (SELECT n.nspname, c.relname, a.attname, a.attnum, a.attnotnull, t.typtype, t.typelem, CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE a.atttypid END AS base, CASE WHEN t.typtype = 'd' THEN t.typtypmod ELSE a.atttypmod END AS mod, CASE WHEN COALESCE(to_jsonb(a) ->> 'attgenerated', '') <> '' THEN 1 ELSE 0 END AS generated FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped JOIN pg_catalog.pg_type t ON t.oid = a.atttypid WHERE c.relkind IN ('r', 'p') AND COALESCE(to_jsonb(c) ->> 'relispartition', 'false') = 'false' AND {}) q ORDER BY nspname, relname, attnum",
            schema_filter(dialect, "n.nspname", schemas)
        ),
        Dialect::MySql => format!(
            "SELECT c.table_schema, c.table_name, c.column_name, c.data_type, c.character_maximum_length, c.numeric_precision, c.numeric_scale, IF(c.is_nullable = 'YES', 1, 0), IF(c.extra LIKE '%GENERATED%' AND c.extra NOT LIKE '%DEFAULT_GENERATED%', 1, 0) FROM information_schema.columns c JOIN information_schema.tables t ON t.table_schema = c.table_schema AND t.table_name = c.table_name WHERE t.table_type = 'BASE TABLE' AND {} ORDER BY c.table_schema, c.table_name, c.ordinal_position",
            schema_filter(dialect, "c.table_schema", schemas)
        ),
        Dialect::Oracle => format!(
            "SELECT c.owner, c.table_name, c.column_name, c.data_type, CASE WHEN c.char_length > 0 THEN c.char_length ELSE c.data_length END, c.data_precision, c.data_scale, CASE WHEN c.nullable = 'Y' THEN 1 ELSE 0 END, CASE WHEN c.virtual_column = 'YES' THEN 1 ELSE 0 END FROM all_tab_cols c JOIN all_tables t ON t.owner = c.owner AND t.table_name = c.table_name WHERE {ORACLE_COLUMNS} AND t.temporary = 'N' AND t.nested = 'NO' AND t.secondary = 'N' AND t.dropped = 'NO' AND (t.iot_type IS NULL OR t.iot_type = 'IOT') AND NOT EXISTS (SELECT 1 FROM all_mviews m WHERE m.owner = t.owner AND m.container_name = t.table_name) AND {} ORDER BY c.owner, c.table_name, c.column_id NULLS LAST, c.internal_column_id",
            schema_filter(dialect, "c.owner", schemas)
        ),
        Dialect::Sqlite => "SELECT '', m.name, c.name, c.type, NULL, NULL, NULL, CASE WHEN c.\"notnull\" <> 0 THEN 0 ELSE 1 END, CASE WHEN c.hidden IN (2, 3) THEN 1 ELSE 0 END FROM sqlite_master m JOIN pragma_table_xinfo(m.name) c WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND c.hidden <> 1 ORDER BY m.name, c.cid".to_string(),
    }
}

/// What holds rows but is not in [`columns_sql`]: schema, table, and
/// `derived` or `not_plain`.
pub fn unread_sql(dialect: Dialect, schemas: &[String]) -> Option<String> {
    Some(match dialect {
        Dialect::Postgres => format!(
            "SELECT n.nspname, c.relname, CASE c.relkind WHEN 'm' THEN 'derived' ELSE 'not_plain' END FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE COALESCE(to_jsonb(c) ->> 'relispartition', 'false') = 'false' AND (c.relkind IN ('f', 'm') OR (c.relkind IN ('r', 'p') AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped))) AND {} ORDER BY 1, 2",
            schema_filter(dialect, "n.nspname", schemas)
        ),
        Dialect::MySql => format!(
            "SELECT t.table_schema, t.table_name, 'not_plain' FROM information_schema.tables t WHERE t.table_type NOT IN ('BASE TABLE', 'VIEW', 'SYSTEM VIEW', 'SEQUENCE', 'TEMPORARY') AND {} ORDER BY t.table_schema, t.table_name",
            schema_filter(dialect, "t.table_schema", schemas)
        ),
        Dialect::Oracle => format!(
            "SELECT t.owner, t.table_name, 'not_plain' FROM all_object_tables t WHERE t.temporary = 'N' AND t.nested = 'NO' AND t.secondary = 'N' AND t.dropped = 'NO' AND {} UNION ALL SELECT m.owner, m.mview_name, 'derived' FROM all_mviews m WHERE {}",
            schema_filter(dialect, "t.owner", schemas),
            schema_filter(dialect, "m.owner", schemas)
        ),
        Dialect::SqlServer | Dialect::Sqlite => return None,
    })
}

/// What the server keeps from this login: `mask`, schema, table, column for a
/// value it alters, and `rows`, schema, table for rows it leaves out.
pub fn hidden_sql(dialect: Dialect, schemas: &[String]) -> Vec<String> {
    match dialect {
        Dialect::SqlServer => {
            let filter = schema_filter(dialect, "s.name", schemas);
            vec![
                // Where rights to single columns exist, the answer for the
                // column counts, because it includes what is denied below a
                // right to the whole database. They came in 2022 (16) and to
                // Azure, whose editions are not 1 to 4; elsewhere only the
                // right to the database exists.
                format!(
                    "SELECT 'mask', s.name, t.name, c.name FROM sys.masked_columns c JOIN sys.tables t ON t.object_id = c.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE c.is_masked = 1 AND COALESCE(CASE WHEN CONVERT(int, SERVERPROPERTY('EngineEdition')) NOT IN (1, 2, 3, 4) OR CONVERT(int, SERVERPROPERTY('ProductMajorVersion')) >= 16 THEN HAS_PERMS_BY_NAME(QUOTENAME(s.name) + '.' + QUOTENAME(t.name), 'OBJECT', 'UNMASK', QUOTENAME(c.name), 'COLUMN') END, HAS_PERMS_BY_NAME(QUOTENAME(DB_NAME()), 'DATABASE', 'UNMASK'), 0) = 0 AND {filter}"
                ),
                // Predicate type 0 filters reads; the others stop writes.
                format!(
                    "SELECT 'rows', s.name, t.name, NULL FROM sys.security_predicates p JOIN sys.security_policies y ON y.object_id = p.object_id AND y.is_enabled = 1 JOIN sys.tables t ON t.object_id = p.target_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE p.predicate_type = 0 AND {filter}"
                ),
            ]
        }
        Dialect::Postgres => vec![format!(
            "SELECT 'rows', n.nspname, c.relname, NULL::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p') AND row_security_active(c.oid) AND {}",
            schema_filter(dialect, "n.nspname", schemas)
        )],
        Dialect::Oracle => vec![format!(
            "SELECT 'rows', p.object_owner, p.object_name, NULL FROM all_policies p WHERE p.enable = 'YES' AND p.sel = 'YES' AND NOT EXISTS (SELECT 1 FROM session_privs WHERE privilege = 'EXEMPT ACCESS POLICY') AND {}",
            schema_filter(dialect, "p.object_owner", schemas)
        )],
        Dialect::MySql | Dialect::Sqlite => Vec::new(),
    }
}

/// 1 when no value can be redacted for this login: it is exempt, or the
/// edition has no redaction.
pub const ORACLE_NEVER_REDACTED: &str = "SELECT CASE WHEN EXISTS (SELECT 1 FROM session_privs WHERE privilege = 'EXEMPT REDACTION POLICY') OR EXISTS (SELECT 1 FROM product_component_version WHERE product LIKE '%Standard Edition%') THEN 1 ELSE 0 END FROM dual";

/// The redacted columns, in the shape of [`hidden_sql`]. Only some logins may
/// read these two views.
pub fn oracle_redaction_sql(schemas: &[String]) -> String {
    format!(
        "SELECT 'mask', c.object_owner, c.object_name, c.column_name FROM sys.redaction_columns c JOIN sys.redaction_policies p ON p.object_owner = c.object_owner AND p.object_name = c.object_name WHERE TRIM(p.enable) = 'YES' AND {}",
        schema_filter(Dialect::Oracle, "c.object_owner", schemas)
    )
}

/// What lets a login see whether Oracle redacts values.
pub fn oracle_redaction_grants(login: &str) -> String {
    let plain = login
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b"_$#".contains(&b));
    let login = if plain && login.starts_with(|c: char| c.is_ascii_uppercase()) {
        login.to_string()
    } else {
        Dialect::Oracle.quote(login)
    };
    format!(
        "GRANT SELECT ON SYS.REDACTION_POLICIES TO {login}; GRANT SELECT ON SYS.REDACTION_COLUMNS TO {login};"
    )
}

pub const ORACLE_LOGIN: &str = "SELECT SYS_CONTEXT('USERENV', 'SESSION_USER') FROM dual";

/// SQL Server: a definition is kept from this user below a right to the whole
/// database, which that right does not tell. Whoever has the right sees what is
/// denied to others too, so only the user itself, `public` and its own roles
/// count. A grantee without a visible name may be one of those. Nothing can be
/// denied to `dbo`.
const DEFINITION_DENIED: &str = "(DATABASE_PRINCIPAL_ID() <> 1 AND EXISTS (SELECT 1 FROM sys.database_permissions p LEFT JOIN sys.database_principals g ON g.principal_id = p.grantee_principal_id WHERE p.state = 'D' AND p.class IN (0, 1, 3) AND p.type IN ('VW', 'CL') AND (p.grantee_principal_id IN (0, DATABASE_PRINCIPAL_ID()) OR g.principal_id IS NULL OR (g.type IN ('R', 'G', 'X') AND COALESCE(IS_MEMBER(g.name), 1) = 1))))";

/// `DENY VIEW SECURITY DEFINITION` can keep a user's own `DENY` entries from it. It
/// hides nothing else that is asked about here. The right came in 2022 and to
/// Azure, like those in `hidden_sql`; nobody asks an older server about it.
const DENIALS_SHOWN: &str = "CASE WHEN CONVERT(int, SERVERPROPERTY('EngineEdition')) NOT IN (1, 2, 3, 4) OR CONVERT(int, SERVERPROPERTY('ProductMajorVersion')) >= 16 THEN COALESCE(HAS_PERMS_BY_NAME(QUOTENAME(DB_NAME()), 'DATABASE', 'VIEW SECURITY DEFINITION'), 1) ELSE 1 END = 1";

/// The same for a login without the right to every definition, which never has
/// that other right: when it is denied, the login does not even see its own user.
/// Somebody who comes in through a Windows or Entra group may have no user, and
/// sees the group instead. That part is not tested against a server.
const OWN_USER_SHOWN: &str = "EXISTS (SELECT 1 FROM sys.database_principals u WHERE u.principal_id = DATABASE_PRINCIPAL_ID() OR (u.type IN ('G', 'X') AND IS_MEMBER(u.name) = 1))";

/// Whether tables may exist that the catalog keeps from this login (1 or 0).
///
/// SQL Server has a second answer, whatever `schemas` names. 1: this login sees
/// every definition in the whole database, so also every security policy, table
/// and foreign key. 0: something may be hidden, or it cannot be known. A `DENY`
/// of `VIEW DEFINITION` or `CONTROL` on any schema or object makes it 0 when it
/// applies to this login, directly, through a role or through `public`. One for
/// somebody else does not. Neither can it be known when the login may not see what
/// is denied to it.
///
/// On MySQL `patterns` says that `_` and `%` in a right stand for other characters,
/// which they stop doing once rights can be taken back in part.
pub fn sight_sql(dialect: Dialect, schemas: &[String], patterns: bool) -> Option<String> {
    Some(match dialect {
        // Rights to the whole database, or to every schema the plan names. A
        // table SELECT is denied on is not listed even so.
        Dialect::SqlServer => {
            let may = |on: &str, class: &str, what: &str| {
                format!("COALESCE(HAS_PERMS_BY_NAME({on}, '{class}', '{what}'), 0) = 1")
            };
            let database = "QUOTENAME(DB_NAME())";
            let definitions = format!(
                "({} AND {DENIALS_SHOWN} AND NOT {DEFINITION_DENIED})",
                may(database, "DATABASE", "VIEW DEFINITION")
            );
            let mut sees = vec![may(database, "DATABASE", "SELECT")];
            if !schemas.is_empty() {
                let each: Vec<String> = schemas
                    .iter()
                    .map(|name| {
                        let on = format!("QUOTENAME(N{})", literal(name));
                        format!(
                            "({} OR {})",
                            may(&on, "SCHEMA", "VIEW DEFINITION"),
                            may(&on, "SCHEMA", "SELECT")
                        )
                    })
                    .collect();
                sees.push(format!("({})", each.join(" AND ")));
            }
            format!(
                "SELECT CASE WHEN {definitions} OR ({OWN_USER_SHOWN} AND ({}) AND NOT EXISTS (SELECT 1 FROM sys.database_permissions p WHERE p.state = 'D' AND p.class IN (0, 1, 3))) THEN 0 ELSE 1 END, CASE WHEN {definitions} THEN 1 ELSE 0 END",
                sees.join(" OR ")
            )
        }
        // Rights held through a role do not show here; then it may be hidden.
        // Compared byte for byte, because `App` and `app` can be two schemas,
        // unless the server itself does not tell the case of names apart.
        Dialect::MySql => {
            let who = MYSQL_GRANTEE;
            let mut names: Vec<String> = schemas.iter().map(|s| my_text(s)).collect();
            if names.is_empty() {
                names.push("DATABASE()".to_string());
            }
            // A name may still be written with the escapes; CHAR(92) is the
            // backslash in every mode of the server.
            let fold =
                |name: &str| format!("IF(@@lower_case_table_names = 0, {name}, LOWER({name}))");
            let fits = |name: &str, of: &str| {
                let (like, granted) = if patterns {
                    ("LIKE", format!("{of}.table_schema"))
                } else {
                    (
                        "=",
                        format!(
                            "REPLACE(REPLACE({of}.table_schema, CONCAT(CHAR(92), '_'), '_'), CONCAT(CHAR(92), '%'), '%')"
                        ),
                    )
                };
                format!(
                    "{of}.grantee = {who} AND CAST({} AS BINARY) {like} CAST({} AS BINARY)",
                    fold(name),
                    fold(&granted)
                )
            };
            // Of several rights that fit, the server uses one and not their sum.
            // Which one differs between servers, so each of them has to do.
            let list = "FROM information_schema.schema_privileges";
            let each: Vec<String> = names
                .iter()
                .map(|name| {
                    format!(
                        "EXISTS (SELECT 1 {list} p WHERE {} AND p.privilege_type = 'SELECT') AND NOT EXISTS (SELECT 1 {list} q WHERE {} AND NOT EXISTS (SELECT 1 {list} s WHERE s.grantee = q.grantee AND CAST(s.table_schema AS BINARY) = CAST(q.table_schema AS BINARY) AND s.privilege_type = 'SELECT'))",
                        fits(name, "p"),
                        fits(name, "q")
                    )
                })
                .collect();
            format!(
                "SELECT CASE WHEN EXISTS (SELECT 1 FROM information_schema.user_privileges u WHERE u.grantee = {who} AND u.privilege_type = 'SELECT') OR ({}) THEN 0 ELSE 1 END",
                each.join(" AND ")
            )
        }
        Dialect::Oracle => format!(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM session_privs WHERE privilege IN ('SELECT ANY TABLE', 'READ ANY TABLE')) OR NOT EXISTS (SELECT 1 FROM all_users u WHERE u.username <> SYS_CONTEXT('USERENV', 'SESSION_USER') AND {}) THEN 0 ELSE 1 END FROM dual",
            schema_filter(dialect, "u.username", schemas)
        ),
        Dialect::Postgres | Dialect::Sqlite => return None,
    })
}

/// MySQL lists what is taken away from a right to every schema only here, in
/// lines that start with REVOKE.
pub const MYSQL_GRANTS: &str = "SHOW GRANTS";
/// This login as the lists of rights write it. Its name may hold an `@` too, so
/// only the last one ends it.
pub const MYSQL_GRANTEE: &str = "CONCAT('''', LEFT(CURRENT_USER(), CHAR_LENGTH(CURRENT_USER()) - CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(), '@', -1)) - 1), '''@''', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '''')";
pub const MYSQL_REVOKES: &str = "SELECT @@global.partial_revokes";
pub const MYSQL_VERSION: &str = "SELECT VERSION()";

/// Text for MySQL. In one mode of the server a backslash is an ordinary
/// character, in the others it is not; hex digits mean the same in both.
pub fn my_text(text: &str) -> String {
    if text.contains('\\') {
        format!(
            "CONVERT(X'{}' USING utf8mb4)",
            super::canon::hex(text.as_bytes())
        )
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

/// Every schema a check of all of them covers, with or without tables this
/// login can see. Only Oracle hides them by leaving their tables out.
pub fn schemas_sql(dialect: Dialect, schemas: &[String]) -> Option<String> {
    (dialect == Dialect::Oracle).then(|| {
        format!(
            "SELECT u.username FROM all_users u WHERE {} ORDER BY u.username",
            schema_filter(dialect, "u.username", schemas)
        )
    })
}

/// What a server says about which database it is, whatever address, login or
/// saved connection leads to it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Identity {
    /// Names. A copy of a whole server has the same ones.
    pub names: Option<String>,
    /// When the server started, or what else differs between such copies.
    pub instance: Option<String>,
    /// Equal only for one database, or a database and its live replica.
    pub same_as: Option<String>,
}

impl Identity {
    /// Whether two answers name one database. `None` when they do not tell.
    pub fn is_same(&self, dialect: Dialect, other: &Self) -> Option<bool> {
        if self.same_as.is_some() && self.same_as == other.same_as {
            return Some(true);
        }
        if let (Some(a), Some(b)) = (&self.names, &other.names)
            && a != b
        {
            return if dialect == Dialect::Oracle && one_cluster(a, b) {
                None
            } else {
                Some(false)
            };
        }
        let (a, b) = (self.instance.as_ref()?, other.instance.as_ref()?);
        if dialect == Dialect::MySql {
            // Worked out from whole seconds, so it can be off.
            let (a, b) = (a.parse::<i64>().ok()?, b.parse::<i64>().ok()?);
            return Some(a.abs_diff(b) <= 2);
        }
        Some(a == b)
    }
}

/// Oracle databases of one name on two hosts are two databases, unless they
/// are instances of a cluster, which are numbered.
fn one_cluster(a: &str, b: &str) -> bool {
    let parts = |text: &str| {
        let mut parts = text.rsplitn(3, '|').map(str::to_string);
        Some((parts.next()?, parts.next()?, parts.next()?))
    };
    match (parts(a), parts(b)) {
        (Some((instance_a, _, name_a)), Some((instance_b, _, name_b))) => {
            name_a == name_b && instance_a != instance_b
        }
        _ => false,
    }
}

/// The three parts of an [`Identity`]. Several statements, best first, where a
/// server may lack a column or the login a right.
pub fn identity_sql(dialect: Dialect) -> &'static [&'static str] {
    match dialect {
        // Azure numbers a database differently in DB_ID() and sys.databases,
        // and its server names are unique, so they need nothing more.
        Dialect::SqlServer => &[
            "SELECT CONVERT(nvarchar(128), SERVERPROPERTY('ServerName')) + N'|' + COALESCE(CONVERT(nvarchar(128), SERVERPROPERTY('MachineName')), N'') + N'|' + CONVERT(nvarchar(30), d.create_date, 126) + N'|' + d.name, CASE WHEN CONVERT(int, SERVERPROPERTY('EngineEdition')) = 5 THEN N'azure' ELSE (SELECT CONVERT(nvarchar(30), t.create_date, 126) FROM sys.databases t WHERE t.name = N'tempdb') END, CONVERT(nvarchar(36), d.group_database_id) FROM sys.databases d WHERE d.name = DB_NAME()",
            "SELECT CONVERT(nvarchar(128), SERVERPROPERTY('ServerName')) + N'|' + COALESCE(CONVERT(nvarchar(128), SERVERPROPERTY('MachineName')), N'') + N'|' + CONVERT(nvarchar(30), d.create_date, 126) + N'|' + d.name, (SELECT CONVERT(nvarchar(30), t.create_date, 126) FROM sys.databases t WHERE t.name = N'tempdb'), NULL FROM sys.databases d WHERE d.name = DB_NAME()",
        ],
        // A standby shares its names with the primary and starts on its own.
        Dialect::Postgres => &[
            "SELECT (SELECT c.system_identifier::text FROM pg_control_system() c) || '|' || d.oid::text, CASE WHEN NOT pg_is_in_recovery() THEN (EXTRACT(EPOCH FROM pg_postmaster_start_time()) * 1000000)::bigint::text || '|' || d.oid::text END, (EXTRACT(EPOCH FROM pg_postmaster_start_time()) * 1000000)::bigint::text || '|' || d.oid::text FROM pg_catalog.pg_database d WHERE d.datname = current_database()",
            "SELECT NULL::text, CASE WHEN NOT pg_is_in_recovery() THEN (EXTRACT(EPOCH FROM pg_postmaster_start_time()) * 1000000)::bigint::text || '|' || d.oid::text END, (EXTRACT(EPOCH FROM pg_postmaster_start_time()) * 1000000)::bigint::text || '|' || d.oid::text FROM pg_catalog.pg_database d WHERE d.datname = current_database()",
        ],
        // The schema is part of every table's name.
        Dialect::MySql => &[
            "SELECT CONCAT(@@server_uuid, '|', @@hostname, '|', @@port), (SELECT CAST(UNIX_TIMESTAMP() - CAST(g.VARIABLE_VALUE AS SIGNED) AS CHAR) FROM performance_schema.global_status g WHERE g.VARIABLE_NAME = 'Uptime'), NULL",
            "SELECT CONCAT(@@server_uuid, '|', @@hostname, '|', @@port), NULL, NULL",
            "SELECT CONCAT(@@hostname, '|', @@port, '|', @@datadir), (SELECT CAST(UNIX_TIMESTAMP() - CAST(g.VARIABLE_VALUE AS SIGNED) AS CHAR) FROM information_schema.GLOBAL_STATUS g WHERE g.VARIABLE_NAME = 'Uptime'), NULL",
        ],
        // Name, host and instance; see `one_cluster`. Few logins may see when
        // the instance started.
        Dialect::Oracle => &[
            "SELECT SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || '/' || SYS_CONTEXT('USERENV', 'CON_NAME') || '|' || SYS_CONTEXT('USERENV', 'SERVER_HOST') || '|' || SYS_CONTEXT('USERENV', 'INSTANCE'), (SELECT TO_CHAR(i.startup_time, 'YYYYMMDDHH24MISS') FROM v$instance i), NULL FROM dual",
            "SELECT SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || '/' || SYS_CONTEXT('USERENV', 'CON_NAME') || '|' || SYS_CONTEXT('USERENV', 'SERVER_HOST') || '|' || SYS_CONTEXT('USERENV', 'INSTANCE'), NULL, NULL FROM dual",
            "SELECT SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || '|' || SYS_CONTEXT('USERENV', 'SERVER_HOST') || '|' || SYS_CONTEXT('USERENV', 'INSTANCE'), NULL, NULL FROM dual",
        ],
        Dialect::Sqlite => &[],
    }
}

/// Schema, table, kind, name, column, position, referenced schema, table and
/// column, special. Several statements where one would be unreadable.
pub fn objects_sql(dialect: Dialect, schemas: &[String]) -> Vec<String> {
    match dialect {
        Dialect::SqlServer => {
            let filter = schema_filter(dialect, "s.name", schemas);
            vec![
                format!(
                    "SELECT s.name, t.name, CASE WHEN i.is_primary_key = 1 THEN 'primary_key' WHEN i.is_unique = 1 THEN 'unique' ELSE 'index' END, i.name, c.name, ic.key_ordinal, NULL, NULL, NULL, CONVERT(int, i.has_filter) FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.key_ordinal > 0 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE t.is_ms_shipped = 0 AND i.type IN (1, 2) AND {filter} ORDER BY s.name, t.name, i.name, ic.key_ordinal"
                ),
                format!(
                    "SELECT s.name, t.name, 'foreign_key', f.name, c.name, k.constraint_column_id, rs.name, rt.name, rc.name, 0 FROM sys.foreign_keys f JOIN sys.tables t ON t.object_id = f.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id JOIN sys.columns c ON c.object_id = k.parent_object_id AND c.column_id = k.parent_column_id JOIN sys.tables rt ON rt.object_id = f.referenced_object_id JOIN sys.schemas rs ON rs.schema_id = rt.schema_id JOIN sys.columns rc ON rc.object_id = k.referenced_object_id AND rc.column_id = k.referenced_column_id WHERE {filter} ORDER BY s.name, t.name, f.name, k.constraint_column_id"
                ),
                format!(
                    "SELECT s.name, t.name, 'check', k.name, '', 1, NULL, NULL, NULL, 0 FROM sys.check_constraints k JOIN sys.tables t ON t.object_id = k.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE {filter} ORDER BY s.name, t.name, k.name"
                ),
            ]
        }
        Dialect::Postgres => {
            let filter = schema_filter(dialect, "n.nspname", schemas);
            vec![
                format!(
                    "SELECT n.nspname, c.relname, CASE WHEN i.indisprimary THEN 'primary_key' WHEN i.indisunique THEN 'unique' ELSE 'index' END, x.relname, COALESCE(a.attname, ''), k.ord, NULL::text, NULL::text, NULL::text, CASE WHEN i.indpred IS NOT NULL OR i.indexprs IS NOT NULL THEN 1 ELSE 0 END FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid CROSS JOIN LATERAL unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, ord) LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.attnum AND k.attnum > 0 WHERE c.relkind IN ('r', 'p') AND COALESCE(to_jsonb(c) ->> 'relispartition', 'false') = 'false' AND k.ord <= COALESCE((to_jsonb(i) ->> 'indnkeyatts')::int, i.indnatts) AND {filter} ORDER BY n.nspname, c.relname, x.relname, k.ord"
                ),
                format!(
                    "SELECT n.nspname, c.relname, CASE k.contype WHEN 'f' THEN 'foreign_key' ELSE 'check' END, k.conname, COALESCE(a.attname, ''), COALESCE(u.ord, 1), rn.nspname, rc.relname, ra.attname, 0 FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace LEFT JOIN LATERAL unnest(k.conkey, k.confkey) WITH ORDINALITY AS u(attnum, refnum, ord) ON k.contype = 'f' LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = u.attnum LEFT JOIN pg_catalog.pg_class rc ON rc.oid = k.confrelid LEFT JOIN pg_catalog.pg_namespace rn ON rn.oid = rc.relnamespace LEFT JOIN pg_catalog.pg_attribute ra ON ra.attrelid = rc.oid AND ra.attnum = u.refnum WHERE k.contype IN ('f', 'c') AND c.relkind IN ('r', 'p') AND COALESCE(to_jsonb(c) ->> 'relispartition', 'false') = 'false' AND {filter} ORDER BY n.nspname, c.relname, k.conname, u.ord"
                ),
            ]
        }
        Dialect::MySql => {
            let statistics = schema_filter(dialect, "s.table_schema", schemas);
            let usage = schema_filter(dialect, "k.table_schema", schemas);
            let checks = schema_filter(dialect, "c.table_schema", schemas);
            vec![
                format!(
                    "SELECT s.table_schema, s.table_name, CASE WHEN s.index_name = 'PRIMARY' THEN 'primary_key' WHEN s.non_unique = 0 THEN 'unique' ELSE 'index' END, s.index_name, COALESCE(s.column_name, ''), s.seq_in_index, NULL, NULL, NULL, IF(s.column_name IS NULL OR s.sub_part IS NOT NULL, 1, 0) FROM information_schema.statistics s WHERE {statistics} ORDER BY s.table_schema, s.table_name, s.index_name, s.seq_in_index"
                ),
                format!(
                    "SELECT k.table_schema, k.table_name, 'foreign_key', k.constraint_name, k.column_name, k.ordinal_position, k.referenced_table_schema, k.referenced_table_name, k.referenced_column_name, 0 FROM information_schema.key_column_usage k WHERE k.referenced_table_name IS NOT NULL AND {usage} ORDER BY k.table_schema, k.table_name, k.constraint_name, k.ordinal_position"
                ),
                format!(
                    "SELECT c.table_schema, c.table_name, 'check', c.constraint_name, '', 1, NULL, NULL, NULL, 0 FROM information_schema.table_constraints c WHERE c.constraint_type = 'CHECK' AND {checks} ORDER BY c.table_schema, c.table_name, c.constraint_name"
                ),
            ]
        }
        Dialect::Oracle => {
            let indexes = schema_filter(dialect, "i.table_owner", schemas);
            let constraints = schema_filter(dialect, "k.owner", schemas);
            vec![
                format!(
                    "SELECT i.table_owner, i.table_name, CASE WHEN i.uniqueness = 'UNIQUE' THEN 'unique' ELSE 'index' END, i.index_name, c.column_name, c.column_position, NULL, NULL, NULL, CASE WHEN i.index_type LIKE 'FUNCTION%' THEN 1 ELSE 0 END FROM all_indexes i JOIN all_ind_columns c ON c.index_owner = i.owner AND c.index_name = i.index_name WHERE i.index_type NOT LIKE '%LOB%' AND {indexes} ORDER BY i.table_owner, i.table_name, i.index_name, c.column_position"
                ),
                format!(
                    "SELECT k.owner, k.table_name, CASE k.constraint_type WHEN 'P' THEN 'primary_key' WHEN 'U' THEN 'unique' ELSE 'foreign_key' END, k.constraint_name, c.column_name, c.position, r.owner, r.table_name, r.column_name, 0 FROM all_constraints k JOIN all_cons_columns c ON c.owner = k.owner AND c.constraint_name = k.constraint_name LEFT JOIN all_cons_columns r ON r.owner = k.r_owner AND r.constraint_name = k.r_constraint_name AND r.position = c.position WHERE k.constraint_type IN ('P', 'U', 'R') AND {constraints} ORDER BY k.owner, k.table_name, k.constraint_name, c.position"
                ),
                // NOT NULL is stored as a check here; it is compared with the
                // columns instead.
                format!(
                    "SELECT k.owner, k.table_name, 'check', k.constraint_name, '', 1, NULL, NULL, NULL, 0 FROM all_constraints k WHERE k.constraint_type = 'C' AND (k.search_condition_vc IS NULL OR k.search_condition_vc NOT LIKE '%IS NOT NULL') AND {constraints} ORDER BY k.owner, k.table_name, k.constraint_name"
                ),
            ]
        }
        Dialect::Sqlite => vec![
            "SELECT '', m.name, 'primary_key', 'primary key', c.name, c.pk, NULL, NULL, NULL, 0 FROM sqlite_master m JOIN pragma_table_info(m.name) c WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND c.pk > 0 ORDER BY m.name, c.pk".to_string(),
            "SELECT '', m.name, CASE WHEN l.\"unique\" THEN 'unique' ELSE 'index' END, l.name, COALESCE(x.name, ''), x.seqno + 1, NULL, NULL, NULL, CASE WHEN l.partial OR x.cid = -2 THEN 1 ELSE 0 END FROM sqlite_master m JOIN pragma_index_list(m.name) l JOIN pragma_index_info(l.name) x WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND l.origin <> 'pk' ORDER BY m.name, l.name, x.seqno".to_string(),
            "SELECT '', m.name, 'foreign_key', 'foreign key ' || f.id, f.\"from\", f.seq + 1, '', f.\"table\", COALESCE(f.\"to\", ''), 0 FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) f WHERE m.type = 'table' ORDER BY m.name, f.id, f.seq".to_string(),
        ],
    }
}

/// Schema, table, column, next value, increment, sequence schema, sequence.
/// `None` where the engine never hands out a used number.
pub fn sequences_sql(dialect: Dialect, schemas: &[String]) -> Option<String> {
    Some(match dialect {
        Dialect::SqlServer => format!(
            "SELECT s.name, t.name, c.name, CONVERT(varchar(40), COALESCE(CONVERT(decimal(38,0), c.last_value) + CONVERT(decimal(38,0), c.increment_value), CONVERT(decimal(38,0), c.seed_value))), CONVERT(varchar(40), CONVERT(decimal(38,0), c.increment_value)), NULL, NULL FROM sys.identity_columns c JOIN sys.tables t ON t.object_id = c.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE t.is_ms_shipped = 0 AND {} ORDER BY s.name, t.name",
            schema_filter(dialect, "s.name", schemas)
        ),
        // Owned sequences (serial, identity), and ones only a default uses.
        Dialect::Postgres => format!(
            "SELECT DISTINCT n.nspname, c.relname, a.attname, NULL::text, (to_jsonb(p) ->> 'seqincrement'), sn.nspname, s.relname FROM (SELECT d.objid AS seq, d.refobjid AS tab, d.refobjsubid AS att FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype IN ('a', 'i') AND d.refobjsubid > 0 UNION SELECT d.refobjid, f.adrelid, f.adnum FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_attrdef f ON f.oid = d.objid WHERE d.classid = 'pg_attrdef'::regclass AND d.refclassid = 'pg_class'::regclass) u JOIN pg_catalog.pg_class s ON s.oid = u.seq AND s.relkind = 'S' JOIN pg_catalog.pg_namespace sn ON sn.oid = s.relnamespace JOIN pg_catalog.pg_class c ON c.oid = u.tab JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = u.att LEFT JOIN pg_catalog.pg_sequence p ON p.seqrelid = s.oid WHERE {}",
            schema_filter(dialect, "n.nspname", schemas)
        ),
        // The position comes from SHOW CREATE TABLE: information_schema may
        // show one up to a day old.
        Dialect::MySql => format!(
            "SELECT c.table_schema, c.table_name, c.column_name, NULL, 1, NULL, NULL FROM information_schema.columns c WHERE c.extra LIKE '%auto_increment%' AND {} ORDER BY c.table_schema, c.table_name",
            schema_filter(dialect, "c.table_schema", schemas)
        ),
        Dialect::Oracle => format!(
            "SELECT i.owner, i.table_name, i.column_name, TO_CHAR(s.last_number), TO_CHAR(s.increment_by), NULL, NULL FROM all_tab_identity_cols i LEFT JOIN all_sequences s ON s.sequence_owner = i.owner AND s.sequence_name = i.sequence_name WHERE {} ORDER BY i.owner, i.table_name",
            schema_filter(dialect, "i.owner", schemas)
        ),
        Dialect::Sqlite => return None,
    })
}

/// The statement that gives one sequence's own position, when it needs one.
pub fn sequence_position_sql(dialect: Dialect, sequence: &Sequence) -> Option<String> {
    match dialect {
        Dialect::Postgres => sequence.sequence.as_ref().map(|s| {
            format!(
                "SELECT last_value::text, CASE WHEN is_called THEN 1 ELSE 0 END FROM {}",
                dialect.table(&s.schema, &s.table)
            )
        }),
        Dialect::MySql => Some(format!(
            "SHOW CREATE TABLE {}",
            dialect.table(&sequence.table.schema, &sequence.table.table)
        )),
        _ => None,
    }
}

/// Read the answer to [`sequence_position_sql`].
pub fn sequence_next(dialect: Dialect, increment: i128, row: &[CellValue]) -> Option<i128> {
    match dialect {
        Dialect::Postgres => {
            let last = text(row, 0)?.parse::<i128>().ok()?;
            Some(if number(row, 1) == Some(1) {
                last + increment
            } else {
                last
            })
        }
        Dialect::MySql => {
            // Table options follow the closing bracket of the column list; a
            // column comment could hold the same words.
            let ddl = text(row, 1)?;
            let options = &ddl[ddl.rfind("\n)")?..];
            match options.split_once("AUTO_INCREMENT=") {
                Some((_, rest)) => rest
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .ok(),
                None => Some(1),
            }
        }
        _ => None,
    }
}

pub type Rows = Vec<Vec<CellValue>>;

/// Read the answer to [`unread_sql`].
pub fn parse_unread(rows: &Rows) -> Vec<LeftOut> {
    rows.iter()
        .map(|row| LeftOut {
            table: table_name(row, 0),
            reason: match text(row, 2).as_deref() {
                Some("derived") => LeftOutReason::Derived,
                _ => LeftOutReason::NotPlain,
            },
        })
        .collect()
}

/// What [`hidden_sql`] found.
#[derive(Debug, Clone, Default)]
pub struct Hidden {
    pub columns: BTreeSet<(TableName, String)>,
    pub rows: BTreeSet<TableName>,
}

impl Hidden {
    pub fn add(&mut self, rows: &Rows) {
        for row in rows {
            let table = table_name(row, 1);
            match text(row, 3) {
                Some(column) => {
                    self.columns.insert((table, column));
                }
                None => {
                    self.rows.insert(table);
                }
            }
        }
    }
}

fn text(row: &[CellValue], at: usize) -> Option<String> {
    match row.get(at)? {
        CellValue::Null => None,
        cell => Some(cell_text(cell, &TypeClass::Other).into_owned()),
    }
}

fn number(row: &[CellValue], at: usize) -> Option<i64> {
    text(row, at)?.trim().parse().ok()
}

fn table_name(row: &[CellValue], at: usize) -> TableName {
    TableName {
        schema: text(row, at).unwrap_or_default(),
        table: text(row, at + 1).unwrap_or_default(),
    }
}

pub fn parse_objects(rows: &Rows) -> Vec<TableObject> {
    let mut found: BTreeMap<(TableName, ObjectKind, String), TableObject> = BTreeMap::new();
    for row in rows {
        let table = table_name(row, 0);
        let kind = match text(row, 2).as_deref() {
            Some("primary_key") => ObjectKind::PrimaryKey,
            Some("unique") => ObjectKind::Unique,
            Some("foreign_key") => ObjectKind::ForeignKey,
            Some("check") => ObjectKind::Check,
            _ => ObjectKind::Index,
        };
        let name = text(row, 3).unwrap_or_default();
        let object = found
            .entry((table.clone(), kind, name.clone()))
            .or_insert_with(|| TableObject {
                table,
                kind,
                name,
                columns: Vec::new(),
                references: (kind == ObjectKind::ForeignKey)
                    .then(|| (table_name(row, 6), Vec::new())),
                special: false,
            });
        match text(row, 4) {
            // Oracle lists a unique constraint and its index under one name.
            Some(column) if object.columns.contains(&column) => {}
            Some(column) if !column.is_empty() => object.columns.push(column),
            _ => object.special |= kind != ObjectKind::Check,
        }
        if let Some((_, columns)) = &mut object.references {
            columns.extend(text(row, 8).filter(|c| !c.is_empty()));
        }
        object.special |= number(row, 9) == Some(1);
    }
    found.into_values().collect()
}

pub fn parse_sequences(rows: &Rows) -> Vec<Sequence> {
    rows.iter()
        .filter_map(|row| {
            Some(Sequence {
                table: table_name(row, 0),
                column: text(row, 2)?,
                next: text(row, 3).and_then(|t| t.trim().parse().ok()),
                increment: text(row, 4)
                    .and_then(|t| t.trim().parse().ok())
                    .unwrap_or(1),
                sequence: text(row, 6).map(|_| table_name(row, 5)),
            })
        })
        .collect()
}

pub fn parse_catalog(dialect: Dialect, columns: &Rows, objects: &[TableObject]) -> Catalog {
    let mut tables: Vec<Table> = Vec::new();
    for row in columns {
        let name = table_name(row, 0);
        if tables.last().is_none_or(|t| t.name != name) {
            tables.push(Table {
                name,
                columns: Vec::new(),
                primary_key: None,
                unique_keys: Vec::new(),
            });
        }
        let table = tables.last_mut().expect("just pushed");
        table.columns.push(Column {
            name: text(row, 2).unwrap_or_default(),
            ty: ColumnType::new(
                dialect,
                &text(row, 3).unwrap_or_default(),
                number(row, 4),
                number(row, 5),
                number(row, 6),
            ),
            nullable: number(row, 7) != Some(0),
            generated: number(row, 8) == Some(1),
        });
    }
    for object in objects.iter().filter(|o| !o.special) {
        let Some(table) = tables.iter_mut().find(|t| t.name == object.table) else {
            continue;
        };
        match object.kind {
            ObjectKind::PrimaryKey => table.primary_key = Some(object.columns.clone()),
            // NULLs may repeat in a unique key, so it identifies rows only
            // when every column is required.
            ObjectKind::Unique
                if object
                    .columns
                    .iter()
                    .all(|c| table.column(c).is_some_and(|c| !c.nullable)) =>
            {
                table.unique_keys.push(object.columns.clone());
            }
            _ => {}
        }
    }
    Catalog { tables }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cells: &[&str]) -> Vec<CellValue> {
        cells
            .iter()
            .map(|c| match *c {
                "NULL" => CellValue::Null,
                c => c
                    .parse::<i64>()
                    .map_or_else(|_| CellValue::String(c.into()), CellValue::I64),
            })
            .collect()
    }

    #[test]
    fn an_oracle_constraint_and_its_index_are_one_object() {
        let same = [
            "S", "T", "unique", "UQ", "QTY", "1", "NULL", "NULL", "NULL", "0",
        ];
        let objects = parse_objects(&vec![row(&same), row(&same)]);
        assert_eq!(objects.len(), 1);
        assert_eq!(objects[0].columns, ["QTY"]);
    }

    #[test]
    fn a_nullable_unique_key_is_not_a_row_key() {
        let columns = vec![
            row(&["s", "t", "a", "integer", "NULL", "NULL", "NULL", "0", "0"]),
            row(&["s", "t", "b", "integer", "NULL", "NULL", "NULL", "1", "0"]),
        ];
        let objects = parse_objects(&vec![
            row(&[
                "s", "t", "unique", "u1", "b", "1", "NULL", "NULL", "NULL", "0",
            ]),
            row(&[
                "s", "t", "unique", "u2", "a", "1", "NULL", "NULL", "NULL", "0",
            ]),
            // Covers part of the table only.
            row(&[
                "s", "t", "unique", "u3", "a", "1", "NULL", "NULL", "NULL", "1",
            ]),
        ]);
        let catalog = parse_catalog(Dialect::Postgres, &columns, &objects);
        assert_eq!(catalog.tables[0].unique_keys, vec![vec!["a".to_string()]]);
    }

    #[test]
    fn sequence_positions_are_the_next_value() {
        let pg =
            |last: &str, called: &str| sequence_next(Dialect::Postgres, 5, &row(&[last, called]));
        assert_eq!(pg("10", "1"), Some(15));
        // setval(…, 10, false): 10 is still to come.
        assert_eq!(pg("10", "0"), Some(10));
        let ddl = |options: &str| {
            sequence_next(
                Dialect::MySql,
                1,
                &[
                    CellValue::String("t".into()),
                    CellValue::String(format!(
                        "CREATE TABLE `t` (\n  `id` int COMMENT 'AUTO_INCREMENT=9'\n) ENGINE=InnoDB{options}"
                    )),
                ],
            )
        };
        assert_eq!(ddl(" AUTO_INCREMENT=42 DEFAULT CHARSET=utf8mb4"), Some(42));
        assert_eq!(ddl(""), Some(1));
    }

    #[test]
    fn an_older_oracle_is_asked_without_the_newer_columns() {
        for sql in [
            columns_sql(Dialect::Oracle, &[]),
            schemas_sql(Dialect::Oracle, &[]).unwrap(),
        ] {
            let older = for_older_oracle(&sql).unwrap();
            assert!(!older.contains("oracle_maintained"), "{older}");
            assert!(!older.contains("user_generated"), "{older}");
        }
        assert_eq!(for_older_oracle("SELECT 1 FROM dual"), None);
    }

    fn names(names: &str, instance: Option<&str>) -> Identity {
        Identity {
            names: Some(names.into()),
            instance: instance.map(Into::into),
            same_as: None,
        }
    }

    #[test]
    fn equal_names_alone_prove_neither_one_database_nor_two() {
        for dialect in [
            Dialect::SqlServer,
            Dialect::Postgres,
            Dialect::MySql,
            Dialect::Oracle,
        ] {
            let same = |a: &Identity, b: &Identity| a.is_same(dialect, b);
            let at = |start| names("srv|db", start);
            assert_eq!(same(&at(None), &at(None)), None, "{dialect:?}");
            assert_eq!(same(&at(Some("100")), &at(None)), None, "{dialect:?}");
            assert_eq!(same(&at(Some("100")), &at(Some("100"))), Some(true));
            // A copy of the whole server, started another time.
            assert_eq!(same(&at(Some("100")), &at(Some("900"))), Some(false));
            assert_eq!(same(&at(None), &names("other|db", None)), Some(false));
            assert_eq!(same(&Identity::default(), &at(Some("1"))), None);
        }
        // MySQL gives whole seconds.
        let my = |start| names("u|h|3306", Some(start));
        assert_eq!(my("100").is_same(Dialect::MySql, &my("101")), Some(true));
    }

    #[test]
    fn a_database_and_its_replica_are_one() {
        let on = |server: &str| Identity {
            same_as: Some("6F9619FF".into()),
            ..names(server, Some("azure"))
        };
        assert_eq!(
            on("a|db").is_same(Dialect::SqlServer, &on("b|db")),
            Some(true)
        );
        assert!(identity_sql(Dialect::SqlServer)[0].contains("group_database_id"));
        assert!(
            identity_sql(Dialect::SqlServer)
                .iter()
                .all(|sql| sql.ends_with("WHERE d.name = DB_NAME()"))
        );
    }

    #[test]
    fn oracle_names_repeat_across_hosts_but_not_within_a_cluster() {
        let same = |a, b| names(a, Some("1")).is_same(Dialect::Oracle, &names(b, Some("1")));
        assert_eq!(same("FREE/PDB|h1|1", "FREE/PDB|h1|1"), Some(true));
        assert_eq!(same("PROD/PDB|h1|1", "PROD/PDB|h2|2"), None);
        assert_eq!(same("FREE/PDB|h1|1", "FREE/PDB|h2|1"), Some(false));
        assert_eq!(same("FREE/A|h1|1", "FREE/B|h1|1"), Some(false));
    }

    #[test]
    fn mysql_names_mean_the_same_in_every_mode() {
        assert_eq!(my_text("o'brien"), "'o''brien'");
        assert_eq!(my_text("a\\b"), "CONVERT(X'615c62' USING utf8mb4)");
        let sql = columns_sql(Dialect::MySql, &["a\\b".into()]);
        assert!(!sql.contains('\\'), "{sql}");
    }

    #[test]
    fn the_grants_name_the_login_as_oracle_needs_it() {
        let grants = oracle_redaction_grants("APP_1");
        assert_eq!(
            grants,
            "GRANT SELECT ON SYS.REDACTION_POLICIES TO APP_1; GRANT SELECT ON SYS.REDACTION_COLUMNS TO APP_1;"
        );
        assert!(oracle_redaction_grants("it's").contains("TO \"it's\";"));
    }

    #[test]
    fn schema_names_are_quoted_as_values() {
        let sql = columns_sql(Dialect::Postgres, &["o'brien".into()]);
        assert!(sql.contains("IN ('o''brien')"), "{sql}");
    }

    #[test]
    fn a_right_to_every_definition_counts_only_when_none_is_denied() {
        for schemas in [vec![], vec!["dbo".to_string()]] {
            let sql = sight_sql(Dialect::SqlServer, &schemas, false).unwrap();
            // Both answers rest on that right: hidden tables, hidden policies.
            let right = "'DATABASE', 'VIEW DEFINITION'), 0) = 1";
            assert_eq!(sql.matches(right).count(), 2, "{sql}");
            let whole = format!("{right} AND {DENIALS_SHOWN} AND NOT {DEFINITION_DENIED}");
            assert_eq!(sql.matches(&whole).count(), 2, "{sql}");
        }
    }

    #[test]
    fn the_right_to_one_column_is_only_asked_where_it_exists() {
        let [masks, _] = &hidden_sql(Dialect::SqlServer, &[])[..] else {
            panic!("two questions");
        };
        let (before, _) = masks.split_once("'COLUMN')").expect("the column");
        let (_, condition) = before.rsplit_once("CASE WHEN ").expect("a condition");
        assert!(
            DENIALS_SHOWN.starts_with(&format!(
                "CASE WHEN {}",
                condition.split(" THEN ").next().unwrap()
            )),
            "{condition}"
        );
        assert!(
            condition.starts_with("CONVERT(int, SERVERPROPERTY('EngineEdition')) NOT IN (1, 2, 3, 4) OR CONVERT(int, SERVERPROPERTY('ProductMajorVersion')) >= 16 THEN HAS_PERMS_BY_NAME("),
            "{condition}"
        );
    }

    #[test]
    fn sql_server_gets_schema_names_in_any_alphabet() {
        let schemas = ["продажи".to_string(), "o'brien".to_string()];
        for sql in hidden_sql(Dialect::SqlServer, &schemas) {
            assert!(sql.contains("IN (N'продажи', N'o''brien')"), "{sql}");
        }
    }
}

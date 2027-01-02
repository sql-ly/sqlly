//! PostgreSQL extensions, pgvector, pg_cron and row-level security: the
//! catalog reads, the measurements and the scripts behind the cockpit tab.
//!
//! Every read is one SELECT for [`crate::tool_read::read_table`], with values
//! cast to text so no driver type can hide one. Every change is a script.

pub mod cron;
pub mod extensions;
pub mod map;
pub mod policies;
pub mod tuning;
pub mod vectors;

use sqlly_core::{CellValue, DatabaseType};

use crate::tool_read::ToolTable;

/// PostgreSQL itself, a managed PostgreSQL, or an engine that keeps its
/// catalogs and extensions. CockroachDB, YugabyteDB and Redshift differ in
/// indexes or catalogs, and the Security Simulator does not know them.
pub fn supports(db: DatabaseType) -> bool {
    use DatabaseType::*;
    matches!(
        db,
        Postgres
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg
    )
}

pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A string literal that reads the same whatever
/// `standard_conforming_strings` says.
pub fn literal(value: &str) -> String {
    let quoted = value.replace('\'', "''");
    if value.contains('\\') {
        format!("E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

/// `value` between dollar quotes whose tag it does not contain.
pub fn dollar_quoted(value: &str) -> String {
    let mut tag = "$job$".to_string();
    let mut n = 0;
    while value.contains(tag.trim_end_matches('$')) {
        n += 1;
        tag = format!("$job{n}$");
    }
    format!("{tag}{value}{tag}")
}

/// A cell exactly as the server sent it: names may start with a space.
pub(crate) fn cell(table: &ToolTable, row: usize, name: &str) -> Option<String> {
    match table.cell(row, &[name])? {
        CellValue::Null | CellValue::Bytes(_) => None,
        CellValue::String(s) => Some(s.clone()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::Bool(b) => Some(b.to_string()),
    }
}

pub(crate) fn flag(table: &ToolTable, row: usize, name: &str) -> bool {
    matches!(
        cell(table, row, name).as_deref(),
        Some("t" | "true" | "on" | "1")
    )
}

/// A JSON array of strings, as `json_agg` writes it.
pub(crate) fn names(json: Option<String>) -> Vec<String> {
    json.and_then(|text| serde_json::from_str::<Vec<Option<String>>>(&text).ok())
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .collect()
}

/// `major.minor` of an extension version such as `0.8.1` or `1.4-1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExtVersion(pub u32, pub u32);

impl ExtVersion {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text
            .trim()
            .split(|c: char| !c.is_ascii_digit())
            .map(|part| part.parse::<u32>().ok());
        let major = parts.next()??;
        Some(Self(major, parts.next().flatten().unwrap_or(0)))
    }
}

/// What the server told about itself. A setting the role may not read is
/// `None`, which is not the same as unset.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServerEnv {
    /// `server_version_num`, such as 160004.
    pub version: u32,
    pub version_text: String,
    pub database: String,
    pub role: String,
    pub superuser: bool,
    pub preload: Option<String>,
    pub cron_database: Option<String>,
    pub cron_timezone: Option<String>,
    pub databases: Vec<String>,
}

impl ServerEnv {
    /// `None` when the role may not read `shared_preload_libraries`.
    pub fn preloads(&self, library: &str) -> Option<bool> {
        let list = self.preload.as_ref()?;
        Some(list.split(',').any(|entry| {
            let entry = entry.trim().trim_matches(['"', '\'']);
            entry.rsplit(['/', '\\']).next() == Some(library)
        }))
    }
}

/// `pg_settings` leaves out what the role may not read, where
/// `current_setting` would fail the whole statement.
pub const ENV_SQL: &str = "SELECT current_setting('server_version_num') AS version_num, \
current_setting('server_version') AS version_text, \
current_database()::text AS db, current_user::text AS role_name, \
(SELECT r.rolsuper::text FROM pg_catalog.pg_roles r WHERE r.rolname = current_user) AS is_super, \
(SELECT s.setting FROM pg_catalog.pg_settings s WHERE s.name = 'shared_preload_libraries') AS preload, \
(SELECT s.setting FROM pg_catalog.pg_settings s WHERE s.name = 'cron.database_name') AS cron_db, \
(SELECT s.setting FROM pg_catalog.pg_settings s WHERE s.name = 'cron.timezone') AS cron_tz, \
(SELECT json_agg(d.datname::text ORDER BY d.datname)::text FROM pg_catalog.pg_database d \
WHERE d.datallowconn AND NOT d.datistemplate) AS dbs";

pub fn read_env(table: &ToolTable) -> Option<ServerEnv> {
    Some(ServerEnv {
        version: cell(table, 0, "version_num")?.trim().parse().ok()?,
        version_text: cell(table, 0, "version_text").unwrap_or_default(),
        database: cell(table, 0, "db")?,
        role: cell(table, 0, "role_name").unwrap_or_default(),
        superuser: flag(table, 0, "is_super"),
        preload: cell(table, 0, "preload"),
        cron_database: cell(table, 0, "cron_db").filter(|name| !name.is_empty()),
        cron_timezone: cell(table, 0, "cron_tz").filter(|name| !name.is_empty()),
        databases: names(cell(table, 0, "dbs")),
    })
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use sqlly_core::ResultColumn;

    pub fn table(columns: &[&str], rows: &[&[Option<&str>]]) -> ToolTable {
        ToolTable {
            columns: columns
                .iter()
                .map(|name| ResultColumn {
                    name: (*name).to_string(),
                    data_type: "text".to_string(),
                    nullable: true,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| match cell {
                            Some(text) => CellValue::String((*text).to_string()),
                            None => CellValue::Null,
                        })
                        .collect()
                })
                .collect(),
            truncated: false,
        }
    }

    /// Every statement the cockpit reads with must pass the read gate, or
    /// the tab shows an error instead of data.
    pub fn assert_read(sql: &str) {
        let verdict =
            sqlly_intel::query::safety::classify_select_only_for(DatabaseType::Postgres, sql);
        assert!(verdict.select_only, "{:?}: {sql}", verdict.reason);
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{assert_read, table};
    use super::*;

    #[test]
    fn quoting_survives_hostile_text() {
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("o'x"), "'o''x'");
        assert_eq!(literal("\\'; DROP"), "E'\\\\''; DROP'");
        let body = "SELECT $job$x$job$";
        let quoted = dollar_quoted(body);
        assert_eq!(quoted, "$job1$SELECT $job$x$job$$job1$");
    }

    #[test]
    fn a_hidden_setting_is_unknown_not_off() {
        assert_read(ENV_SQL);
        let mut env = read_env(&table(
            &["version_num", "db", "preload", "dbs"],
            &[&[
                Some("160004"),
                Some("app"),
                None,
                Some("[\"app\",\"postgres\"]"),
            ]],
        ))
        .unwrap();
        assert_eq!(env.preloads("pg_cron"), None);
        assert_eq!(env.databases, ["app", "postgres"]);
        env.preload = Some("pg_stat_statements, '$libdir/pg_cron'".into());
        assert_eq!(env.preloads("pg_cron"), Some(true));
        assert_eq!(env.preloads("cron"), Some(false));
    }

    #[test]
    fn extension_versions_compare_by_number() {
        assert_eq!(ExtVersion::parse("1.4-1"), Some(ExtVersion(1, 4)));
        assert!(ExtVersion::parse("0.10.0") > ExtVersion::parse("0.7.4"));
        assert_eq!(ExtVersion::parse("unpackaged"), None);
    }
}

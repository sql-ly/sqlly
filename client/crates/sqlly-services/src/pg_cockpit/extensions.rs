//! Installed and available extensions.

use super::{ExtVersion, ServerEnv, cell, ident};
use crate::tool_read::ToolTable;

/// The outer join keeps an installed extension whose files are gone.
pub const EXTENSIONS_SQL: &str = "SELECT COALESCE(a.name, e.extname)::text AS name, \
e.extversion AS installed, a.default_version AS available, n.nspname::text AS schema_name, \
a.comment AS about \
FROM pg_catalog.pg_available_extensions a \
FULL JOIN pg_catalog.pg_extension e ON e.extname = a.name \
LEFT JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
ORDER BY (e.extname IS NULL), 1";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extension {
    pub name: String,
    pub installed: Option<String>,
    /// `None` when the server no longer has the files.
    pub available: Option<String>,
    pub schema: Option<String>,
    pub about: Option<String>,
}

impl Extension {
    pub fn can_update(&self) -> bool {
        matches!((&self.installed, &self.available), (Some(a), Some(b)) if a != b)
    }

    pub fn version(&self) -> Option<ExtVersion> {
        ExtVersion::parse(self.installed.as_deref()?)
    }
}

pub fn read_extensions(table: &ToolTable) -> Vec<Extension> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(Extension {
                name: cell(table, row, "name")?,
                installed: cell(table, row, "installed"),
                available: cell(table, row, "available"),
                schema: cell(table, row, "schema_name"),
                about: cell(table, row, "about"),
            })
        })
        .collect()
}

/// Libraries that do nothing until the server starts with them loaded.
pub fn needs_preload(name: &str) -> bool {
    matches!(
        name,
        "pg_cron" | "pg_stat_statements" | "timescaledb" | "pgaudit" | "citus"
    )
}

/// Why installing would fail or do nothing, as far as the server said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallBlock {
    NotPreloaded,
    /// pg_cron can only be created in the database it is configured for.
    OtherDatabase,
}

pub fn install_block(name: &str, env: &ServerEnv) -> Option<InstallBlock> {
    if needs_preload(name) && env.preloads(name) == Some(false) {
        return Some(InstallBlock::NotPreloaded);
    }
    let cron_elsewhere = name == "pg_cron"
        && env
            .cron_database
            .as_ref()
            .is_some_and(|db| *db != env.database);
    cron_elsewhere.then_some(InstallBlock::OtherDatabase)
}

pub fn install_script(name: &str) -> String {
    format!("CREATE EXTENSION IF NOT EXISTS {};\n", ident(name))
}

pub fn update_script(name: &str) -> String {
    format!("ALTER EXTENSION {} UPDATE;\n", ident(name))
}

/// Without CASCADE, so the server refuses while anything depends on it.
pub fn remove_script(name: &str) -> String {
    format!("DROP EXTENSION {};\n", ident(name))
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{assert_read, table};
    use super::*;

    #[test]
    fn an_extension_without_files_stays_listed_and_cannot_update() {
        assert_read(EXTENSIONS_SQL);
        let found = read_extensions(&table(
            &["name", "installed", "available", "schema_name"],
            &[
                &[Some("gone"), Some("1.0"), None, Some("ext")],
                &[Some("vector"), Some("0.7.0"), Some("0.8.1"), Some("ext")],
            ],
        ));
        assert!(!found[0].can_update());
        assert!(found[1].can_update());
        assert_eq!(found[1].version(), Some(ExtVersion(0, 7)));
    }

    #[test]
    fn install_is_blocked_only_on_what_the_server_said() {
        let mut env = ServerEnv {
            database: "app".into(),
            ..ServerEnv::default()
        };
        assert_eq!(install_block("pg_cron", &env), None, "settings are hidden");
        env.preload = Some(String::new());
        assert_eq!(
            install_block("pg_cron", &env),
            Some(InstallBlock::NotPreloaded)
        );
        env.preload = Some("pg_cron".into());
        env.cron_database = Some("postgres".into());
        assert_eq!(
            install_block("pg_cron", &env),
            Some(InstallBlock::OtherDatabase)
        );
        assert_eq!(remove_script("a\"b"), "DROP EXTENSION \"a\"\"b\";\n");
    }
}

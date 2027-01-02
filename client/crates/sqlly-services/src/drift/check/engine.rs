//! Which rules an engine gets, and versions as servers and people write them.

use std::fmt;

use serde::{Deserialize, Serialize};
use sqlly_lang::sqlmodel::DatabaseType;

/// Engines that lock and rewrite tables the same way. An engine that only
/// speaks another's protocol has a family of its own: PostgreSQL's lock rules
/// say nothing true about CockroachDB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Family {
    Postgres,
    MySql,
    MariaDb,
    SqlServer,
    Oracle,
    Sqlite,
    ClickHouse,
    /// Only the rules about losing data and breaking callers are known.
    Other,
}

impl Family {
    pub fn of(db: DatabaseType) -> Self {
        use DatabaseType as D;
        match db {
            D::Postgres
            | D::AmazonAuroraPostgres
            | D::AmazonRdsPostgres
            | D::AzurePostgresFlexible
            | D::CloudSqlPostgres
            | D::Neon
            | D::Supabase => Self::Postgres,
            D::MySql
            | D::AmazonAurora
            | D::AmazonRds
            | D::AzureMySqlFlexible
            | D::CloudSqlMySql => Self::MySql,
            D::MariaDb => Self::MariaDb,
            D::SqlServer | D::AzureSqlDatabase => Self::SqlServer,
            D::Oracle => Self::Oracle,
            D::Sqlite | D::LibSql => Self::Sqlite,
            D::ClickHouse => Self::ClickHouse,
            _ => Self::Other,
        }
    }

    pub fn is_mysql_like(self) -> bool {
        matches!(self, Self::MySql | Self::MariaDb)
    }

    /// Whether SQLly has rules about locks and rewrites here. Without them a
    /// clean result says nothing about blocking, and the report says so.
    pub fn has_lock_rules(self) -> bool {
        self != Self::Other
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// The first dotted number in `text`: `16`, `8.0.36-log`,
    /// `PostgreSQL 15.4 on x86_64`, `10.11.6-MariaDB`.
    pub fn parse(text: &str) -> Option<Self> {
        let start = text.find(|c: char| c.is_ascii_digit())?;
        let number = text[start..]
            .split(|c: char| !(c.is_ascii_digit() || c == '.'))
            .next()?;
        let mut parts = number.split('.').map(|p| p.parse::<u32>().ok());
        Some(Self::new(
            parts.next().flatten()?,
            parts.next().flatten().unwrap_or(0),
            parts.next().flatten().unwrap_or(0),
        ))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.major)?;
        if self.minor > 0 || self.patch > 0 {
            write!(f, ".{}", self.minor)?;
        }
        if self.patch > 0 {
            write!(f, ".{}", self.patch)?;
        }
        Ok(())
    }
}

/// SQL Server versions are known by their year.
pub fn sql_server_year(version: Version) -> u32 {
    match version.major {
        year if year >= 2000 => year,
        10 => 2008,
        11 => 2012,
        12 => 2014,
        13 => 2016,
        14 => 2017,
        15 => 2019,
        16 => 2022,
        17 => 2025,
        older if older < 10 => 2005,
        _ => 2025,
    }
}

/// The engine a person names on a command line or a tool names in its files.
pub fn engine_named(name: &str) -> Option<DatabaseType> {
    let key: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    let known = match key.as_str() {
        "postgres" | "postgresql" | "pg" => DatabaseType::Postgres,
        "mysql" => DatabaseType::MySql,
        "mariadb" => DatabaseType::MariaDb,
        "sqlserver" | "mssql" | "tsql" => DatabaseType::SqlServer,
        "azuresql" => DatabaseType::AzureSqlDatabase,
        "oracle" => DatabaseType::Oracle,
        "sqlite" | "sqlite3" => DatabaseType::Sqlite,
        "cockroachdb" | "cockroach" | "crdb" => DatabaseType::CockroachDb,
        "clickhouse" => DatabaseType::ClickHouse,
        "duckdb" => DatabaseType::DuckDb,
        _ => {
            return DatabaseType::ALL.into_iter().find(|db| {
                let display: String = db
                    .display_name()
                    .chars()
                    .filter(char::is_ascii_alphanumeric)
                    .collect();
                display.eq_ignore_ascii_case(&key) && db.speaks_sql()
            });
        }
    };
    Some(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_from_what_servers_print() {
        let v = |text| Version::parse(text).unwrap();
        assert_eq!(v("PostgreSQL 15.4 on x86_64"), Version::new(15, 4, 0));
        assert_eq!(v("8.0.36-log"), Version::new(8, 0, 36));
        assert_eq!(v("10.11.6-MariaDB-1"), Version::new(10, 11, 6));
        assert_eq!(v("9.6."), Version::new(9, 6, 0));
        assert_eq!(Version::parse("latest"), None);
        assert_eq!(v("16").to_string(), "16");
        assert_eq!(v("8.0.12").to_string(), "8.0.12");
    }

    #[test]
    fn a_server_that_only_speaks_the_protocol_gets_no_lock_rules() {
        assert!(!Family::of(DatabaseType::CockroachDb).has_lock_rules());
        assert!(!Family::of(DatabaseType::YugabyteDb).has_lock_rules());
        assert!(!Family::of(DatabaseType::TiDb).has_lock_rules());
        assert!(Family::of(DatabaseType::Supabase).has_lock_rules());
    }

    #[test]
    fn engines_are_found_by_name() {
        assert_eq!(engine_named("postgresql"), Some(DatabaseType::Postgres));
        assert_eq!(engine_named("SQL Server"), Some(DatabaseType::SqlServer));
        assert_eq!(engine_named("nonsense"), None);
    }
}

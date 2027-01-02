//! What a server spends its time on: ranked statements over a stated period,
//! their plans and plan history, index advice for the whole workload, and
//! who is blocking whom.
//!
//! Every statement here is a read except [`locks::end_session_sql`] and the
//! index scripts of [`advisor`], which callers show or confirm first.

pub mod advisor;
pub mod capture;
pub mod catalog;
pub mod locks;
pub mod period;
pub mod regression;
pub mod snapshot;
pub mod stats;
pub mod store;

use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lang::sqlmodel::ConnectionKind;
use tokio_util::sync::CancellationToken;

use crate::QueryExecutor;
use crate::masking::MaskingRules;
use crate::tool_read::{ErrorMask, ReadError, ToolTable, read_table};

/// Rows one catalog or statistics read keeps.
pub const READ_CAP: usize = 20_000;

/// The engines with statement statistics this module can read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    SqlServer,
    Postgres,
    MySql,
    MariaDb,
    ClickHouse,
    Oracle,
}

impl Engine {
    /// `None` for an engine that keeps no statement statistics SQLly reads.
    pub fn of(db: DatabaseType) -> Option<Self> {
        match db {
            // Both speak a wire protocol listed below but keep their
            // statement statistics somewhere else.
            DatabaseType::CockroachDb | DatabaseType::TiDb => return None,
            DatabaseType::MariaDb => return Some(Self::MariaDb),
            _ => {}
        }
        match db.connection_kind() {
            ConnectionKind::Tds => Some(Self::SqlServer),
            ConnectionKind::PostgresWire => Some(Self::Postgres),
            ConnectionKind::MySqlWire => Some(Self::MySql),
            ConnectionKind::ClickHouseHttp => Some(Self::ClickHouse),
            ConnectionKind::OracleNet => Some(Self::Oracle),
            _ => None,
        }
    }

    /// Secondary B-tree indexes and row locks exist: index advice and the
    /// lock view apply.
    pub fn has_indexes_and_locks(self) -> bool {
        self != Self::ClickHouse
    }
}

/// Where a read goes: the executor and the connection, together.
#[derive(Clone)]
pub struct Target {
    pub executor: Arc<dyn QueryExecutor>,
    pub profile: ConnectionProfile,
    pub engine: Engine,
    pub mask: ErrorMask,
}

impl Target {
    pub fn new(
        executor: Arc<dyn QueryExecutor>,
        profile: &ConnectionProfile,
        rules: MaskingRules,
    ) -> Option<Self> {
        Some(Self {
            executor,
            profile: profile.clone(),
            engine: Engine::of(profile.database_type)?,
            mask: ErrorMask::new(rules, profile),
        })
    }

    pub async fn read(
        &self,
        sql: &str,
        cancel: &CancellationToken,
    ) -> Result<ToolTable, ReadError> {
        read_table(self.executor.clone(), &self.profile, sql, READ_CAP, cancel)
            .await
            .map_err(|error| self.mask.error(sql, error))
    }

    /// The server's error for `sql`, which may be a statement of the user's
    /// that ran just now, without the stored values it quotes.
    pub(crate) fn failed(&self, sql: &str, message: &str) -> ReadError {
        ReadError::Failed(self.mask.text(sql, message))
    }
}

/// A string literal for `engine`, safe for any content.
pub(crate) fn literal(engine: Engine, text: &str) -> String {
    let quoted = text.replace('\'', "''");
    match engine {
        Engine::SqlServer => format!("N'{quoted}'"),
        Engine::MySql | Engine::MariaDb | Engine::ClickHouse => {
            format!("'{}'", quoted.replace('\\', "\\\\"))
        }
        Engine::Postgres | Engine::Oracle => format!("'{quoted}'"),
    }
}

/// A yes/no cell, however the driver shaped it.
pub(crate) fn flag(table: &ToolTable, row: usize, name: &str) -> bool {
    table.text(row, &[name]).is_some_and(|text| {
        matches!(
            text.to_ascii_lowercase().as_str(),
            "1" | "t" | "true" | "y" | "yes"
        )
    })
}

#[cfg(test)]
pub(crate) mod testing {
    use sqlly_core::{
        CellValue, ConnectionProfile, DatabaseType, ResultColumn, SecretProvider, SecretRef,
    };

    use crate::tool_read::ToolTable;

    pub fn profile(db: DatabaseType) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "workload-test",
            "localhost",
            "reader",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database_type = db;
        profile
    }

    /// A result of text cells; an empty string is a null.
    pub fn table(columns: &[&str], rows: &[&[&str]]) -> ToolTable {
        ToolTable {
            columns: columns
                .iter()
                .map(|name| ResultColumn {
                    name: (*name).to_string(),
                    data_type: "text".into(),
                    nullable: true,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| match *cell {
                            "" => CellValue::Null,
                            text => CellValue::String(text.to_string()),
                        })
                        .collect()
                })
                .collect(),
            truncated: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_that_keep_their_statistics_elsewhere_are_not_offered() {
        assert_eq!(
            Engine::of(DatabaseType::AzureSqlDatabase),
            Some(Engine::SqlServer)
        );
        assert_eq!(Engine::of(DatabaseType::Neon), Some(Engine::Postgres));
        assert_eq!(Engine::of(DatabaseType::MariaDb), Some(Engine::MariaDb));
        for db in [
            DatabaseType::CockroachDb,
            DatabaseType::TiDb,
            DatabaseType::Sqlite,
            DatabaseType::Redshift,
        ] {
            assert_eq!(Engine::of(db), None, "{db:?}");
        }
    }

    #[test]
    fn a_hostile_name_stays_inside_its_literal() {
        assert_eq!(literal(Engine::Postgres, "a'; DROP"), "'a''; DROP'");
        assert_eq!(literal(Engine::MySql, "a\\' OR 1"), "'a\\\\'' OR 1'");
    }
}

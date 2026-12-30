//! One connection held for the length of a run.

use sqlly_core::{CellValue, ConnectionProfile, StudioError, StudioResult};
use sqlly_engines::fault::StatementFault;
use sqlly_engines::{mysql, pg, sqlite, tds};

use super::engine::CopyEngine;
use super::messages::{failure, message};
use super::schema::{number, text};

enum Client {
    Tds(Box<tds::TdsClient>),
    Pg(pg::PgClient),
    MySql(mysql::MySqlClient),
    Sqlite(sqlite::SqliteClient),
}

pub struct Session {
    engine: CopyEngine,
    client: Client,
}

/// What a MySQL server says about where its data comes from.
struct Replication {
    server: Option<String>,
    /// The servers it copies from or shares its data with, empty when there
    /// are none, `None` when this login may not see them.
    sources: Option<String>,
    read_only: bool,
}

/// Whether two PostgreSQL databases of the same name are one, when no lock is
/// shared. A standby has the system identifier of its primary, so two known
/// ones settle it. Otherwise a server in recovery may be a standby of the
/// other.
fn standby(here: Option<&str>, there: Option<&str>, recovering: Option<bool>) -> Option<bool> {
    match (here, there) {
        (Some(here), Some(there)) => Some(here == there),
        _ => (recovering == Some(false)).then_some(false),
    }
}

/// Whether two SQL Server databases of the same name may be replicas of each
/// other. `writable` is false when either is read-only or did not say, and
/// `links` is the number of geo-replication links, `None` when unreadable.
fn mirrored(writable: bool, links: Option<u64>) -> Option<bool> {
    (writable && links == Some(0)).then_some(false)
}

/// Whether databases of the same name on two MySQL servers are one database
/// kept in step. `None` when that cannot be ruled out.
fn replicates(here: &Replication, there: &Replication) -> Option<bool> {
    let follows = |one: &Replication, other: &Replication| {
        one.sources
            .as_ref()
            .zip(other.server.as_ref())
            .is_some_and(|(sources, server)| sources.contains(server.as_str()))
    };
    if follows(here, there) || follows(there, here) {
        return Some(true);
    }
    // A replica of some third server, which the other may follow as well, a
    // server that takes no writes, or one that does not say.
    let unclear = |one: &Replication| one.read_only || one.sources.as_deref() != Some("");
    if unclear(here) || unclear(there) {
        return None;
    }
    Some(false)
}

/// What a failed statement may say. A database's own message quotes values:
/// the one that did not convert, the key that was there twice.
fn refused(fault: StatementFault) -> StudioError {
    match fault {
        StatementFault::Server(code) => failure("errors.server_refused", &[("code", &code)]),
        StatementFault::Connection => failure("errors.connection_lost", &[]),
        StatementFault::Other => failure("errors.statement_failed", &[]),
    }
}

/// Signing in reads no rows, so its errors stay. Startup SQL can read any.
fn not_opened(error: StudioError) -> StudioError {
    match error {
        StudioError::QueryExecution(_) | StudioError::QueryExecutionMessage(_) => {
            failure("errors.startup_failed", &[])
        }
        StudioError::Connection(text) if text.starts_with("Startup SQL failed") => {
            failure("errors.startup_failed", &[])
        }
        error => error,
    }
}

impl Session {
    pub async fn open(profile: &ConnectionProfile) -> StudioResult<Self> {
        let Some(engine) = CopyEngine::for_database(profile.database_type) else {
            return Err(failure(
                "errors.unsupported_engine",
                &[("engine_name", profile.database_type.display_name())],
            ));
        };
        let client = match engine {
            CopyEngine::SqlServer => Client::Tds(Box::new(
                crate::own_tds::open(profile).await.map_err(not_opened)?,
            )),
            CopyEngine::Postgres => Client::Pg(pg::open_client(profile).await.map_err(not_opened)?),
            CopyEngine::MySql => {
                Client::MySql(mysql::open_client(profile).await.map_err(not_opened)?)
            }
            CopyEngine::Sqlite => {
                Client::Sqlite(sqlite::open_client(profile).await.map_err(not_opened)?)
            }
        };
        let mut session = Self { engine, client };
        // Values travel as text, so both ends must read it the same way.
        match engine {
            CopyEngine::Postgres => {
                // Without row security the server refuses to read a table whose
                // policies would hide rows, in place of leaving them out.
                session
                    .execute(
                        "SET datestyle = 'ISO, YMD'; SET timezone = 'UTC'; SET intervalstyle = 'postgres'; SET extra_float_digits = 3; SET standard_conforming_strings = on; SET statement_timeout = 0; SET synchronize_seqscans = off; SET row_security = off",
                    )
                    .await?;
            }
            CopyEngine::MySql => {
                session
                    .execute("SET SESSION time_zone = '+00:00', SESSION sql_mode = 'STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,ALLOW_INVALID_DATES'")
                    .await?;
                session.execute("SET NAMES utf8mb4").await?;
            }
            CopyEngine::SqlServer => {
                session
                    .execute("SET NOCOUNT ON; SET XACT_ABORT ON; SET ANSI_NULLS, QUOTED_IDENTIFIER, ANSI_PADDING, ANSI_WARNINGS, ARITHABORT, CONCAT_NULL_YIELDS_NULL ON; SET NUMERIC_ROUNDABORT OFF; SET DATEFORMAT ymd")
                    .await?;
            }
            CopyEngine::Sqlite => {}
        }
        Ok(session)
    }

    pub fn engine(&self) -> CopyEngine {
        self.engine
    }

    pub async fn query(&mut self, sql: &str) -> StudioResult<Vec<Vec<CellValue>>> {
        let sets = match &mut self.client {
            Client::Tds(client) => tds::query_rows_or_fault(client, sql).await,
            Client::Pg(client) => pg::query_rows_or_fault(client, sql).await,
            Client::MySql(client) => mysql::query_rows_or_fault(client, sql).await,
            Client::Sqlite(client) => sqlite::query_rows_or_fault(client, sql).await,
        }
        .map_err(refused)?;
        Ok(sets
            .into_iter()
            .next()
            .map(|set| set.rows)
            .unwrap_or_default())
    }

    pub async fn execute(&mut self, sql: &str) -> StudioResult<()> {
        match &mut self.client {
            Client::Tds(client) => tds::execute_batch_or_fault(client, sql).await,
            Client::Pg(client) => pg::execute_batch_or_fault(client, sql).await,
            Client::MySql(client) => mysql::execute_batch_or_fault(client, sql).await,
            Client::Sqlite(client) => sqlite::execute_batch_or_fault(client, sql).await,
        }
        .map_err(refused)
    }

    /// Ends the transaction with `sql` and says so only when nothing is open.
    pub async fn commit(&mut self, sql: &str) -> StudioResult<()> {
        self.execute(sql).await?;
        match &mut self.client {
            Client::Tds(client) => crate::own_tds::after_commit(client).await.saved(),
            _ => Ok(()),
        }
    }

    pub async fn count(&mut self, sql: &str) -> StudioResult<u64> {
        let rows = self.query(sql).await?;
        // An answer that cannot be read is not a zero.
        number(rows.first().and_then(|row| row.first()))
            .and_then(|value| u64::try_from(value).ok())
            .ok_or_else(|| failure("errors.no_count", &[]))
    }

    /// Starts one read-only view of the source for the whole run. Returns a
    /// warning when the server cannot give a consistent one.
    pub async fn begin_reading(&mut self) -> StudioResult<Option<sqlly_core::DisplayMessage>> {
        match self.engine {
            CopyEngine::Postgres => {
                self.execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                    .await?;
            }
            CopyEngine::MySql => {
                self.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                    .await?;
                self.execute("START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY")
                    .await?;
            }
            CopyEngine::Sqlite => {
                self.execute("PRAGMA query_only = ON").await?;
                self.execute("BEGIN").await?;
            }
            CopyEngine::SqlServer => {
                let state = self
                    .query("SELECT CAST(snapshot_isolation_state AS int) FROM sys.databases WHERE database_id = DB_ID()")
                    .await?;
                let on = number(state.first().and_then(|row| row.first())) == Some(1);
                if !on {
                    // There is no read-only mode to ask for, so whatever a
                    // condition might write is at least rolled back.
                    self.execute("BEGIN TRANSACTION").await?;
                    return Ok(Some(message("warnings.no_snapshot", &[])));
                }
                self.execute("SET TRANSACTION ISOLATION LEVEL SNAPSHOT; BEGIN TRANSACTION")
                    .await?;
            }
        }
        Ok(None)
    }

    /// Ends the view. Nothing was written, so a failure here does not matter.
    pub async fn end_reading(&mut self) {
        let _ = match self.engine {
            CopyEngine::SqlServer => {
                self.execute("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
                    .await
            }
            CopyEngine::Sqlite => {
                let ended = self.execute("ROLLBACK").await;
                let _ = self.execute("PRAGMA query_only = OFF").await;
                ended
            }
            _ => self.execute("ROLLBACK").await,
        };
    }

    /// The name the open connection has for its database. The profile may not
    /// name one, and the server then picks it.
    pub async fn database(&mut self) -> StudioResult<String> {
        let sql = match self.engine {
            CopyEngine::SqlServer => "SELECT DB_NAME()",
            CopyEngine::Postgres => "SELECT current_database()::text",
            CopyEngine::MySql => "SELECT DATABASE()",
            CopyEngine::Sqlite => return Ok("main".to_string()),
        };
        let rows = self.query(sql).await?;
        let name = text(rows.first().and_then(|row| row.first()));
        if name.trim().is_empty() {
            return Err(failure("errors.no_database", &[]));
        }
        Ok(name)
    }

    async fn replication(&mut self) -> Replication {
        // A row without an id is a replica that has not connected yet, and
        // the members of a group all hold the same data.
        const REPLICAS: &str = "SELECT CONCAT((SELECT COALESCE(GROUP_CONCAT(CONCAT('replica ', SOURCE_UUID)), '') FROM performance_schema.replication_connection_status), (SELECT COALESCE(GROUP_CONCAT(CONCAT(' member ', MEMBER_ID)), '') FROM performance_schema.replication_group_members WHERE MEMBER_STATE <> 'OFFLINE'))";
        Replication {
            server: self.answer("SELECT @@server_uuid").await,
            sources: match self.answer(REPLICAS).await {
                Some(sources) => Some(sources),
                None => self.mariadb_sources().await,
            },
            read_only: self
                .answer("SELECT CAST(@@global.read_only AS CHAR)")
                .await
                .as_deref()
                != Some("0"),
        }
    }

    /// MariaDB has none of MySQL's replication tables. `None` for everything
    /// that is not a plain "no".
    async fn mariadb_sources(&mut self) -> Option<String> {
        let replicas = self.query("SHOW ALL SLAVES STATUS").await.ok()?;
        let cluster = self.answer("SELECT CAST(@@wsrep_on AS CHAR)").await?;
        Some(if replicas.is_empty() && cluster == "0" {
            String::new()
        } else {
            "replica".to_string()
        })
    }

    /// Copies that a server keeps in step have the same name on both sides.
    async fn same_name(&mut self, other: &mut Self) -> Option<bool> {
        let (here, there) = (self.database().await.ok()?, other.database().await.ok()?);
        Some(here.to_lowercase() == there.to_lowercase())
    }

    /// Geo-replication links of an Azure SQL database. `Some(0)` on servers
    /// without that feature.
    async fn geo_links(&mut self) -> Option<u64> {
        match self
            .answer("SELECT CONVERT(varchar(10), SERVERPROPERTY('EngineEdition'))")
            .await?
            .as_str()
        {
            "5" => self
                .count("SELECT COUNT(*) FROM sys.dm_geo_replication_link_status")
                .await
                .ok(),
            // A managed instance does not show its failover group here.
            "8" => None,
            _ => Some(0),
        }
    }

    async fn answer(&mut self, sql: &str) -> Option<String> {
        let rows = self.query(sql).await.ok()?;
        rows.first().map(|row| text(row.first()))
    }

    /// Whether `other` is this same database, found by taking a named lock
    /// there and looking for it here. Neither changes any data, and unlike
    /// [`Self::identity`] it does not depend on what each login may see.
    /// `None` when the server does not allow it.
    pub async fn shares_database(&mut self, other: &mut Self) -> Option<bool> {
        if self.engine != other.engine {
            return Some(false);
        }
        let token = uuid::Uuid::new_v4();
        match self.engine {
            CopyEngine::SqlServer => {
                // Replicas of one availability group database: the same data
                // on servers that share no locks.
                const GROUP: &str = "SELECT COALESCE(CONVERT(varchar(36), group_database_id), '') FROM sys.databases WHERE database_id = DB_ID()";
                let groups = (self.answer(GROUP).await, other.answer(GROUP).await);
                if let (Some(here), Some(there)) = &groups
                    && !here.is_empty()
                    && here == there
                {
                    return Some(true);
                }
                let name = format!("sqlly-{token}");
                other
                    .execute(&format!(
                        "EXEC sp_getapplock @Resource = N'{name}', @LockMode = 'Exclusive', @LockOwner = 'Session', @LockTimeout = 0"
                    ))
                    .await
                    .ok()?;
                let held = other
                    .answer(&format!(
                        "SELECT APPLOCK_MODE('public', N'{name}', 'Session')"
                    ))
                    .await;
                let free = self
                    .answer(&format!(
                        "SELECT APPLOCK_TEST('public', N'{name}', 'Exclusive', 'Session')"
                    ))
                    .await;
                let _ = other
                    .execute(&format!(
                        "EXEC sp_releaseapplock @Resource = N'{name}', @LockOwner = 'Session'"
                    ))
                    .await;
                if held.as_deref() != Some("Exclusive") {
                    return None;
                }
                match free?.as_str() {
                    "0" => return Some(true),
                    "1" => {}
                    _ => return None,
                }
                // A source that subscribes to publications: a row deleted in
                // the publishing target would go here as well.
                const SUBSCRIBES: &str = "SELECT CASE WHEN OBJECT_ID(N'dbo.MSreplication_subscriptions') IS NULL AND OBJECT_ID(N'dbo.sysmergesubscriptions') IS NULL THEN '0' ELSE '1' END";
                if self.answer(SUBSCRIBES).await.as_deref() != Some("0") {
                    return None;
                }
                if !self.same_name(other).await? {
                    return Some(false);
                }
                if groups.0.is_none() || groups.1.is_none() {
                    return None;
                }
                // Log shipping, mirrors, readable secondaries: read-only.
                const WRITABLE: &str =
                    "SELECT CONVERT(varchar(20), DATABASEPROPERTYEX(DB_NAME(), 'Updateability'))";
                let writable = self.answer(WRITABLE).await.as_deref() == Some("READ_WRITE")
                    && other.answer(WRITABLE).await.as_deref() == Some("READ_WRITE");
                mirrored(writable, self.geo_links().await)
            }
            CopyEngine::Postgres => {
                let id = token.as_u64_pair().0 as i64;
                let take = format!("SELECT pg_try_advisory_lock({id})::text");
                let release = format!("SELECT pg_advisory_unlock({id})");
                if other.answer(&take).await?.as_str() != "true" {
                    return None;
                }
                let free = self.answer(&take).await;
                if free.as_deref() == Some("true") {
                    let _ = self.query(&release).await;
                }
                let _ = other.query(&release).await;
                if free?.as_str() != "true" {
                    return Some(true);
                }
                // A source that subscribes to publications: a row deleted in
                // the publishing target would go here as well.
                const SUBSCRIPTIONS: &str = "SELECT count(subname)::text FROM pg_subscription WHERE subdbid = (SELECT oid FROM pg_database WHERE datname = current_database())";
                if self.answer(SUBSCRIPTIONS).await.as_deref() != Some("0") {
                    return None;
                }
                if !self.same_name(other).await? {
                    return Some(false);
                }
                const SYSTEM: &str = "SELECT system_identifier::text FROM pg_control_system()";
                const RECOVERING: &str = "SELECT (pg_is_in_recovery() OR current_setting('transaction_read_only')::boolean)::text";
                let recovering = match (
                    self.answer(RECOVERING).await.as_deref(),
                    other.answer(RECOVERING).await.as_deref(),
                ) {
                    (Some("false"), Some("false")) => Some(false),
                    (Some(_), Some(_)) => Some(true),
                    _ => None,
                };
                standby(
                    self.answer(SYSTEM).await.as_deref(),
                    other.answer(SYSTEM).await.as_deref(),
                    recovering,
                )
            }
            CopyEngine::MySql => {
                // The lock is per server, so the names decide after it.
                let name = format!("sqlly-{token}");
                if other
                    .answer(&format!("SELECT CAST(GET_LOCK('{name}', 0) AS CHAR)"))
                    .await?
                    .as_str()
                    != "1"
                {
                    return None;
                }
                let free = self
                    .answer(&format!("SELECT CAST(IS_FREE_LOCK('{name}') AS CHAR)"))
                    .await;
                let _ = other.query(&format!("SELECT RELEASE_LOCK('{name}')")).await;
                let same_name = self.same_name(other).await?;
                match free?.as_str() {
                    "0" => Some(same_name),
                    // A replica has the same data under the same name.
                    "1" if same_name => {
                        replicates(&self.replication().await, &other.replication().await)
                    }
                    "1" => Some(false),
                    _ => None,
                }
            }
            CopyEngine::Sqlite => Some(self.identity().await? == other.identity().await?),
        }
    }

    /// Something only this database has, whatever name or address was used to
    /// reach it. `None` when the server will not say.
    pub async fn identity(&mut self) -> Option<String> {
        let sql = match self.engine {
            CopyEngine::SqlServer => {
                "SELECT CONCAT(CONVERT(nvarchar(200), SERVERPROPERTY('ServerName')), '/', DB_ID(), '/', (SELECT CONVERT(varchar(33), create_date, 126) FROM sys.databases WHERE database_id = DB_ID()))"
            }
            CopyEngine::Postgres => {
                "SELECT (SELECT system_identifier::text FROM pg_control_system()) || '/' || (SELECT oid::text FROM pg_database WHERE datname = current_database())"
            }
            CopyEngine::MySql => "SELECT CONCAT(@@server_uuid, '/', DATABASE())",
            CopyEngine::Sqlite => "SELECT file FROM pragma_database_list WHERE name = 'main'",
        };
        let first = match self.query(sql).await {
            Ok(rows) => rows,
            // Managed servers may refuse pg_control_system, and MariaDB has
            // no server_uuid: fall back to where and since when it runs.
            Err(_) => {
                let fallback = match self.engine {
                    CopyEngine::Postgres => {
                        "SELECT concat_ws('/', inet_server_addr()::text, inet_server_port()::text, pg_postmaster_start_time()::text, (SELECT oid::text FROM pg_database WHERE datname = current_database()))"
                    }
                    CopyEngine::MySql => {
                        "SELECT CONCAT_WS('/', @@hostname, @@port, @@datadir, DATABASE())"
                    }
                    _ => return None,
                };
                self.query(fallback).await.ok()?
            }
        };
        let value = text(first.first().and_then(|row| row.first()));
        if self.engine == CopyEngine::Sqlite {
            return std::fs::canonicalize(&value)
                .ok()
                .map(|path| path.to_string_lossy().into_owned());
        }
        (!value.is_empty()).then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replica_and_its_source_are_one_database() {
        let server = |id: &str, sources: Option<&str>, read_only| Replication {
            server: Some(id.into()),
            sources: sources.map(str::to_string),
            read_only,
        };
        let primary = server("aaa", Some(""), false);
        let other = server("ccc", Some(""), false);
        let replica = server("bbb", Some("replica aaa"), true);
        assert_eq!(replicates(&replica, &primary), Some(true));
        assert_eq!(replicates(&primary, &replica), Some(true));
        assert_eq!(replicates(&primary, &other), Some(false));
        for unclear in [
            // A replica of a server that is neither: the target may follow it.
            server("bbb", Some("replica ddd"), false),
            // One that has not connected yet, and a member of a group.
            server("bbb", Some("replica "), false),
            server("bbb", Some(" member bbb"), false),
            // Not allowed to look, whether or not it takes writes.
            server("bbb", None, true),
            server("bbb", None, false),
            // Shared storage, such as an Aurora reader.
            server("bbb", Some(""), true),
        ] {
            assert_eq!(replicates(&unclear, &primary), None);
            assert_eq!(replicates(&primary, &unclear), None);
        }
    }

    #[test]
    fn a_standby_or_a_mirror_is_never_called_another_database() {
        assert_eq!(standby(Some("7"), Some("7"), Some(true)), Some(true));
        assert_eq!(standby(Some("7"), Some("8"), Some(true)), Some(false));
        assert_eq!(standby(None, Some("8"), Some(true)), None);
        assert_eq!(standby(None, None, None), None);
        assert_eq!(standby(None, None, Some(false)), Some(false));
        assert_eq!(mirrored(true, Some(0)), Some(false));
        assert_eq!(mirrored(false, Some(0)), None);
        assert_eq!(mirrored(true, Some(1)), None);
        assert_eq!(mirrored(true, None), None);
    }
}

//! One private connection for a change request, and its transaction.
//!
//! These are raw engine primitives: no connection policy is applied here. The
//! callers (`preview`, `run`) own every check. Clients come from no pool and
//! are dropped afterwards, so a failed run can never leave its transaction or
//! its session settings to another query.

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DatabaseType, MaterializedResultSet, SqlParam,
    StudioError, StudioResult,
};
use sqlly_engines::{duckdb, mysql, pg, sqlite, tds};

use super::ChangeResult;

/// How long a run waits for another session's lock before giving up.
const LOCK_WAIT_SECONDS: u32 = 10;

#[async_trait]
pub trait ChangeSession: Send {
    fn database_type(&self) -> DatabaseType;
    /// Rows of the last result set.
    async fn query(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>>;
    /// Runs one statement as written and returns how many rows it changed.
    async fn execute(&mut self, sql: &str) -> StudioResult<u64>;
    /// Transaction control and session settings.
    async fn batch(&mut self, sql: &str) -> StudioResult<()>;
    /// Whether foreign key checks were off before SQLLY switched them on.
    fn key_checks_were_off(&self) -> bool {
        false
    }
}

/// Opens sessions to one target. A second one is needed after a lost commit.
#[async_trait]
pub trait Connector: Send + Sync {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>>;
}

pub struct ProfileConnector(pub ConnectionProfile);

#[async_trait]
impl Connector for ProfileConnector {
    async fn open(&self) -> ChangeResult<Box<dyn ChangeSession>> {
        super::check_connection(&self.0)?;
        let db = self.0.database_type;
        let client = match db.connection_kind() {
            ConnectionKind::Tds => Client::Tds(Box::new(tds::open_client(&self.0).await?)),
            ConnectionKind::PostgresWire => Client::Pg(pg::open_client(&self.0).await?),
            ConnectionKind::MySqlWire => {
                Client::MySql(mysql::open_client_found_rows(&self.0).await?)
            }
            ConnectionKind::SqliteFile => Client::Sqlite(sqlite::open_client(&self.0).await?),
            _ => Client::DuckDb(duckdb::open_client(&self.0).await?),
        };
        let mut session = EngineSession {
            db,
            client,
            key_checks_were_off: false,
        };
        // After the connection's startup SQL, which can switch them off.
        if let Some(sql) = key_checks_sql(db) {
            session.key_checks_were_off = !are_on(&session.query(sql, &[]).await?);
        }
        session.batch(&setup_sql(db)).await?;
        Ok(Box::new(session))
    }
}

enum Client {
    Tds(Box<tds::TdsClient>),
    Pg(pg::PgClient),
    MySql(mysql::MySqlClient),
    Sqlite(sqlite::SqliteClient),
    DuckDb(duckdb::DuckDbClient),
}

struct EngineSession {
    db: DatabaseType,
    client: Client,
    key_checks_were_off: bool,
}

/// Asks whether foreign keys are checked, where a session can switch that off.
pub(super) fn key_checks_sql(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        ConnectionKind::MySqlWire => Some("SELECT @@SESSION.foreign_key_checks"),
        ConnectionKind::SqliteFile => Some("PRAGMA foreign_keys"),
        _ => None,
    }
}

pub(super) fn are_on(answer: &[Vec<CellValue>]) -> bool {
    matches!(
        answer.first().and_then(|row| row.first()),
        Some(CellValue::I64(1) | CellValue::Bool(true))
    )
}

#[async_trait]
impl ChangeSession for EngineSession {
    fn database_type(&self) -> DatabaseType {
        self.db
    }

    fn key_checks_were_off(&self) -> bool {
        self.key_checks_were_off
    }

    async fn query(&mut self, sql: &str, params: &[SqlParam]) -> StudioResult<Vec<Vec<CellValue>>> {
        let sets = match &mut self.client {
            Client::Tds(c) => tds::query_rows_on_client(c, sql, params).await?,
            Client::Pg(c) => pg::query_rows_on_client(c, sql, params).await?,
            Client::MySql(c) => mysql::query_rows_on_client(c, sql, params).await?,
            Client::Sqlite(c) => sqlite::query_rows_on_client(c, sql, params).await?,
            Client::DuckDb(c) => duckdb::query_rows_on_client(c, sql, params).await?,
        };
        rows_of_last(sets)
    }

    async fn execute(&mut self, sql: &str) -> StudioResult<u64> {
        match &mut self.client {
            // Affected-row totals include rows changed by triggers;
            // @@ROWCOUNT is the statement's own.
            Client::Tds(c) => {
                let sets = tds::query_rows_on_client(
                    c,
                    &format!("{sql}\n;SELECT CONVERT(bigint, @@ROWCOUNT);"),
                    &[],
                )
                .await?;
                let count = sets
                    .last()
                    .and_then(|s| s.rows.first())
                    .and_then(|r| r.first());
                match count {
                    Some(CellValue::I64(n)) => Ok(u64::try_from(*n).unwrap_or(u64::MAX)),
                    _ => Err(StudioError::QueryExecution(
                        "the server did not report how many rows changed".into(),
                    )),
                }
            }
            Client::Pg(c) => pg::execute_params_on_client(c, sql, &[]).await,
            Client::MySql(c) => mysql::execute_params_on_client(c, sql, &[]).await,
            Client::Sqlite(c) => sqlite::execute_params_on_client(c, sql, &[]).await,
            Client::DuckDb(c) => duckdb::execute_params_on_client(c, sql, &[]).await,
        }
    }

    async fn batch(&mut self, sql: &str) -> StudioResult<()> {
        match &mut self.client {
            Client::Tds(c) => tds::execute_batch_on_client(c, sql).await,
            Client::Pg(c) => pg::execute_batch_on_client(c, sql).await,
            Client::MySql(c) => {
                for part in sql.split(";\n").filter(|p| !p.trim().is_empty()) {
                    mysql::execute_batch_on_client(c, part).await?;
                }
                Ok(())
            }
            Client::Sqlite(c) => sqlite::execute_batch_on_client(c, sql).await,
            Client::DuckDb(c) => duckdb::execute_batch_on_client(c, sql).await,
        }
    }
}

/// The rows of the last result set. A SELECT always sends one, even without
/// rows, so none at all is an answer that did not arrive, not zero rows.
fn rows_of_last(sets: Vec<MaterializedResultSet>) -> StudioResult<Vec<Vec<CellValue>>> {
    match sets.into_iter().next_back() {
        Some(set) => Ok(set.rows),
        None => Err(StudioError::QueryExecution(
            "the server ended its answer without a result".into(),
        )),
    }
}

/// Session settings that make output exact and waiting bounded. None of them
/// changes what the approved statement means.
pub(super) fn setup_sql(db: DatabaseType) -> String {
    let wait = LOCK_WAIT_SECONDS;
    match db.connection_kind() {
        ConnectionKind::Tds => {
            format!(
                "SET IMPLICIT_TRANSACTIONS OFF; SET XACT_ABORT ON; SET NOCOUNT OFF; SET LOCK_TIMEOUT {};",
                wait * 1000
            )
        }
        ConnectionKind::PostgresWire => format!(
            "SET standard_conforming_strings = on; SET DateStyle = 'ISO'; SET IntervalStyle = 'postgres'; \
             SET extra_float_digits = 3; SET lock_timeout = '{wait}s'"
        ),
        // Without the checks a delete would leave rows elsewhere that refer to
        // nothing, and no foreign key would do what the preview announces.
        ConnectionKind::MySqlWire => format!(
            "SET SESSION innodb_lock_wait_timeout = {wait};\n\
             SET SESSION foreign_key_checks = 1"
        ),
        ConnectionKind::SqliteFile => format!(
            "PRAGMA busy_timeout = {}; PRAGMA foreign_keys = ON",
            wait * 1000
        ),
        _ => "SELECT 1".into(),
    }
}

/// Starts the read-only transaction a preview runs in.
pub(super) fn begin_read_sql(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        // T-SQL has no read-only transaction; the preview only sends SELECTs
        // and always rolls back.
        ConnectionKind::Tds => "BEGIN TRANSACTION",
        ConnectionKind::PostgresWire => "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        ConnectionKind::MySqlWire => {
            "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ;\nSTART TRANSACTION READ ONLY"
        }
        ConnectionKind::SqliteFile => "BEGIN",
        _ => "BEGIN TRANSACTION",
    }
}

/// Starts the transaction a run happens in. Nobody can add, change or remove
/// a matching row between the check and the commit without failing one side.
pub(super) fn begin_write_sql(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRANSACTION",
        ConnectionKind::PostgresWire if db == DatabaseType::CockroachDb => {
            "BEGIN ISOLATION LEVEL SERIALIZABLE"
        }
        ConnectionKind::PostgresWire => "BEGIN ISOLATION LEVEL REPEATABLE READ",
        ConnectionKind::MySqlWire => {
            "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE;\nSTART TRANSACTION"
        }
        ConnectionKind::SqliteFile => "BEGIN IMMEDIATE",
        _ => "BEGIN TRANSACTION",
    }
}

pub(super) fn commit_sql(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => "COMMIT TRANSACTION",
        _ => "COMMIT",
    }
}

/// Something only this run's own transaction has. A trigger can commit and
/// start another transaction, which a count of open ones cannot tell apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Mark {
    /// SQL Server: a lock that ends with the transaction that took it.
    Lock(String),
    /// PostgreSQL: the transaction's number.
    Number(String),
    /// Here nothing but SQLLY or a lost connection ends the transaction, and
    /// both show as an error.
    NotNeeded,
}

/// Marks the transaction that was just begun.
pub(super) async fn mark(session: &mut dyn ChangeSession) -> ChangeResult<Mark> {
    let db = session.database_type();
    let mark = match db.connection_kind() {
        ConnectionKind::Tds => {
            let name = format!("sqlly-change-{}", uuid::Uuid::new_v4().simple());
            session
                .batch(&format!(
                    "EXEC sys.sp_getapplock @Resource = N'{name}', @LockMode = 'Exclusive', \
                     @LockOwner = 'Transaction', @LockTimeout = 0"
                ))
                .await?;
            Mark::Lock(name)
        }
        ConnectionKind::PostgresWire
            if !matches!(db, DatabaseType::CockroachDb | DatabaseType::YugabyteDb) =>
        {
            let rows = session.query(CURRENT_NUMBER, &[]).await?;
            match rows.first().and_then(|r| r.first()) {
                Some(CellValue::String(number)) => Mark::Number(number.clone()),
                _ => return Err(no_transaction()),
            }
        }
        ConnectionKind::MySqlWire => {
            // Should the transaction end early, what follows is still not kept
            // unless someone commits it.
            session.batch("SET SESSION autocommit = 0").await?;
            Mark::NotNeeded
        }
        _ => Mark::NotNeeded,
    };
    if is_ours(session, &mark).await {
        Ok(mark)
    } else {
        Err(no_transaction())
    }
}

pub(super) const CURRENT_NUMBER: &str = "SELECT pg_catalog.txid_current()::text";

/// Whether the marked transaction is still the open one, at its first level:
/// a COMMIT inside a second level would keep nothing. No answer counts as no.
pub(super) async fn is_ours(session: &mut dyn ChangeSession, mark: &Mark) -> bool {
    let (sql, wanted) = match mark {
        Mark::NotNeeded => return true,
        Mark::Number(number) => (CURRENT_NUMBER.to_string(), number.as_str()),
        Mark::Lock(name) => (
            format!(
                "SELECT CONCAT(@@TRANCOUNT, ' ', APPLOCK_MODE('public', N'{name}', 'Transaction'))"
            ),
            "1 Exclusive",
        ),
    };
    let rows = session.query(&sql, &[]).await.unwrap_or_default();
    matches!(rows.first().and_then(|r| r.first()), Some(CellValue::String(found)) if found == wanted)
}

/// After COMMIT: whether no transaction is left. Only SQL Server can answer a
/// COMMIT and still have one open.
pub(super) async fn is_closed(session: &mut dyn ChangeSession) -> bool {
    if session.database_type().connection_kind() != ConnectionKind::Tds {
        return true;
    }
    let rows = session
        .query("SELECT CONVERT(bigint, @@TRANCOUNT)", &[])
        .await;
    rows.is_ok_and(|rows| rows.first().and_then(|r| r.first()) == Some(&CellValue::I64(0)))
}

/// What PostgreSQL itself says became of a marked transaction, when it still
/// knows: `Some(true)` committed, `Some(false)` rolled back.
pub(super) async fn recorded_end(session: &mut dyn ChangeSession, number: &str) -> Option<bool> {
    let number: u64 = number.parse().ok()?;
    let sql = format!("SELECT pg_catalog.txid_status({number})::text");
    let rows = session.query(&sql, &[]).await.ok()?;
    match rows.first()?.first()? {
        CellValue::String(state) if state == "committed" => Some(true),
        CellValue::String(state) if state == "aborted" => Some(false),
        _ => None,
    }
}

pub(super) fn no_transaction() -> super::ChangeError {
    super::refuse(
        "services.data_change.errors.transaction",
        "The database did not keep to the transaction SQLLY asked for, so a rollback could not be promised",
    )
}

pub(super) fn rollback_sql(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION",
        _ => "ROLLBACK",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_result_is_not_zero_rows() {
        let empty = vec![MaterializedResultSet::default()];
        assert!(rows_of_last(empty).is_ok_and(|rows| rows.is_empty()));
        assert!(rows_of_last(Vec::new()).is_err());
    }
}

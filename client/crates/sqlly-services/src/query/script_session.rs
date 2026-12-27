//! One connection held for a whole script run, on every engine that has a
//! session to hold: the script's transactions, `USE`, `SET` and temporary
//! tables then last from one statement to the next.
//!
//! SQL Server runs its batches through [`super::producer`]; the other engines
//! run here. Opening, asking about and ending the session is here for all.

use sqlly_core::{
    CellValue, ConnectionKind, ConnectionProfile, DatabaseType, DisplayMessage, EventBus,
    RowSender, StudioError, StudioResult,
};
use sqlly_engines::driver::is_connection_lost;

use super::ScriptTransactionState;
use super::manual_tx::{self, PinnedClient, PinnedSessions, SingleTransaction, TransactionEnd};
use super::producer::{self, CancelSlot};

/// Set right after the single transaction begins on MySQL / MariaDB. A
/// commit removes it, so it says whether that transaction is still the one
/// that is open.
const MARK: &str = "sqlly_script_run";

/// A script's connection, taken out of its slot to run one statement.
pub(super) struct Claimed {
    key: String,
    client: PinnedClient,
}

/// The pinned connection a statement of a script must run on. `None` when
/// `session` is not a script's, or runs on SQL Server's own path; an error
/// when the connection is gone: another one would run the statement outside
/// the script's transaction and settings.
pub(super) fn claim(
    session: Option<&str>,
    profile: &ConnectionProfile,
    pinned: &PinnedSessions,
) -> StudioResult<Option<Claimed>> {
    let Some(session) = session else {
        return Ok(None);
    };
    let key = crate::tds_pool::TdsPool::pool_key(Some(session), profile);
    if !pinned.follows_use(&key) {
        return Ok(None);
    }
    let lost = pinned.state(&key) == Some(manual_tx::ManualTxState::Lost);
    if !lost && profile.database_type.connection_kind() == ConnectionKind::Tds {
        return Ok(None);
    }
    match pinned.take(&key)? {
        Some(client) => Ok(Some(Claimed { key, client })),
        None => Err(StudioError::Connection(
            "the script's connection was lost".into(),
        )),
    }
}

/// Run one statement on the script's connection and put the connection back
/// unless it broke. Dropping this future drops the connection, and the server
/// rolls back what it had open.
pub(super) async fn run(
    claimed: Claimed,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &RowSender,
    pinned: &PinnedSessions,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    use sqlly_engines as e;
    let Claimed { key, mut client } = claimed;
    let rows = Some(rows_tx);
    // Whether the connection broke, as far as the client itself can tell.
    let mut broken = false;
    let result = match &mut client {
        PinnedClient::Tds(_) => Err(StudioError::Other("pinned client kind mismatch".into())),
        PinnedClient::Pg(c) => {
            producer::register_pg_cancel(cancel_slot, c);
            let result = e::pg::execute_on_client(c, profile, sql, events, rows).await;
            broken = c.is_closed();
            result
        }
        PinnedClient::MySql(c) => {
            producer::register_mysql_cancel(c, profile, cancel_slot).await;
            let result = e::mysql::execute_on_client(c, profile, sql, events, rows).await;
            broken = c.is_closed()
                || matches!(&result, Ok(outcome) if outcome.database_confirmation_failed);
            result.map(|_| ())
        }
        PinnedClient::Sqlite(c) => {
            producer::register_sqlite_cancel(cancel_slot, c);
            e::sqlite::execute_on_client(c, profile, sql, events, rows).await
        }
        PinnedClient::DuckDb(c) => {
            producer::register_duckdb_cancel(cancel_slot, c);
            e::duckdb::execute_on_client(c, profile, sql, events, rows).await
        }
        PinnedClient::Oracle(c) => {
            producer::register_oracle_cancel(cancel_slot, c);
            let result = e::oracle::execute_on_client(c, profile, sql, events, rows).await;
            broken = matches!(&result, Err(error) if oracle_session_gone(&error.to_string()));
            result
        }
        PinnedClient::ClickHouse(c) => {
            producer::register_clickhouse_cancel(cancel_slot, c);
            e::clickhouse::execute_on_client(c, profile, sql, events, rows).await
        }
        PinnedClient::LibSql(stream) => {
            producer::register_libsql_cancel(cancel_slot, stream.client());
            let result = e::libsql::execute_on_stream(stream, profile, sql, events, rows).await;
            broken = !stream.is_open();
            result
        }
        PinnedClient::Redshift(c) => {
            super::warehouse::register_redshift_cancel(c, events, cancel_slot);
            let result = e::redshift::execute_on_client(c, profile, sql, events, rows).await;
            broken = c.is_closed();
            result
        }
    };
    if broken || matches!(&result, Err(error) if is_connection_lost(error)) {
        pinned.mark_lost(&key);
    } else {
        pinned.put_back(&key, client);
    }
    result.map(|()| None)
}

/// Oracle reports a broken session as an error of the statement.
fn oracle_session_gone(message: &str) -> bool {
    [
        "ORA-00028",
        "ORA-01012",
        "ORA-02396",
        "ORA-03113",
        "ORA-03114",
        "ORA-03135",
        "ORA-12537",
        "ORA-12571",
        "DPI-1010",
        "DPI-1080",
    ]
    .iter()
    .any(|code| message.contains(code))
}

/// Connect for a script. `None` when the engine has no session to hold.
/// PostgreSQL, MySQL and SQL Server connect through their pools instead.
pub(super) async fn connect(
    profile: &ConnectionProfile,
    begin: bool,
) -> StudioResult<Option<PinnedClient>> {
    use sqlly_engines as e;
    Ok(Some(match profile.database_type.connection_kind() {
        ConnectionKind::SqliteFile => PinnedClient::Sqlite(e::sqlite::open_client(profile).await?),
        ConnectionKind::DuckDbFile => PinnedClient::DuckDb(e::duckdb::open_client(profile).await?),
        // SQLLY commits each Oracle statement as it runs, except inside a
        // transaction it began itself.
        ConnectionKind::OracleNet if begin => {
            PinnedClient::Oracle(e::oracle::open_client_manual_commit(profile).await?)
        }
        ConnectionKind::OracleNet => PinnedClient::Oracle(e::oracle::open_client(profile).await?),
        ConnectionKind::ClickHouseHttp => {
            PinnedClient::ClickHouse(e::clickhouse::open_client(profile).await?)
        }
        ConnectionKind::HranaHttp => PinnedClient::LibSql(e::libsql::LibSqlStream::open(
            e::libsql::open_client(profile).await?,
        )),
        ConnectionKind::RedshiftWire => {
            let ready = crate::cloud_auth::warehouse::signed_in(profile).await?;
            PinnedClient::Redshift(super::warehouse::open_redshift(profile, &ready).await?)
        }
        _ => return Ok(None),
    }))
}

/// Begin the single transaction. Returns the server's id for it, where it has
/// one.
pub(super) async fn begin(
    client: &mut PinnedClient,
    db: DatabaseType,
) -> StudioResult<Option<String>> {
    match client {
        PinnedClient::Oracle(c) => {
            // Oracle begins a transaction at the first change; ask for one
            // now so it has an id to compare with.
            return sqlly_engines::oracle::execute_returning_text_on_client(
                c,
                "BEGIN :id := DBMS_TRANSACTION.LOCAL_TRANSACTION_ID(TRUE); END;",
                &[],
                "id",
            )
            .await
            .map(|(_, id)| id);
        }
        PinnedClient::Pg(c) if db == DatabaseType::CockroachDb => {
            // On by default since v25.2: DDL would commit the transaction.
            // Older versions do not know the setting and never do that.
            let _ =
                sqlly_engines::pg::execute_batch_on_client(c, "SET autocommit_before_ddl = off")
                    .await;
        }
        _ => {}
    }
    client
        .batch(manual_tx::begin_sql(db.connection_kind()))
        .await?;
    match client {
        PinnedClient::MySql(_) => {
            client.batch(&format!("SAVEPOINT {MARK}")).await?;
            Ok(None)
        }
        // SQL Server 2014 has no CURRENT_TRANSACTION_ID; the open
        // transaction count is then all there is.
        PinnedClient::Tds(_) => Ok(client
            .scalar("SELECT CONVERT(varchar(40), CURRENT_TRANSACTION_ID())")
            .await
            .ok()
            .flatten()),
        PinnedClient::DuckDb(_) => client.scalar("SELECT txid_current()::VARCHAR").await,
        _ => Ok(None),
    }
}

/// Whether a transaction is open on the script's connection; with `single`,
/// whether it is still the one [`begin`] began. `ending` allows a check that
/// drops the script's own savepoints on MySQL.
pub(super) async fn transaction_state(
    client: &mut PinnedClient,
    single: Option<&SingleTransaction>,
    ending: bool,
) -> StudioResult<ScriptTransactionState> {
    use ScriptTransactionState::{Aborted, Ended, Open, Untraceable};
    let mark = single.and_then(|single| single.id.as_deref());
    let same = |id: Option<String>| match (mark, id) {
        (_, None) => Ended,
        (Some(mark), Some(id)) if mark != id => Ended,
        _ => Open,
    };
    match client {
        PinnedClient::Tds(_) => {
            let count = client.scalar("SELECT @@TRANCOUNT").await?;
            if count.as_deref().is_none_or(|n| n == "0") {
                return Ok(Ended);
            }
            if mark.is_none() {
                return Ok(if single.is_some() { Untraceable } else { Open });
            }
            client
                .scalar("SELECT CONVERT(varchar(40), CURRENT_TRANSACTION_ID())")
                .await
                .map(same)
        }
        PinnedClient::Pg(_) => {
            // Refused outside a transaction and in an aborted one, which
            // refuses everything else too.
            match client
                .batch(&format!("SAVEPOINT {MARK}; RELEASE SAVEPOINT {MARK}"))
                .await
            {
                Ok(()) => Ok(Open),
                Err(_) if client.batch("SELECT 1").await.is_ok() => Ok(Ended),
                Err(error) if client.is_gone() => Err(error),
                Err(_) => Ok(Aborted),
            }
        }
        PinnedClient::MySql(c) => {
            if !sqlly_engines::mysql::in_transaction(c).await? {
                return Ok(Ended);
            }
            if single.is_none() || !ending {
                return Ok(Open);
            }
            match client.batch(&format!("RELEASE SAVEPOINT {MARK}")).await {
                Ok(()) => Ok(Open),
                // 1305: there is no such savepoint.
                Err(error) if error.to_string().contains("1305") => Ok(Ended),
                Err(error) => Err(error),
            }
        }
        // Not the refused BEGIN below: that error makes DuckDB abort the
        // transaction it was asked about.
        PinnedClient::DuckDb(_) if mark.is_some() => {
            match client.scalar("SELECT txid_current()::VARCHAR").await {
                Ok(id) => Ok(same(id)),
                Err(error) if error.to_string().contains("aborted") => Ok(Aborted),
                Err(error) => Err(error),
            }
        }
        PinnedClient::Sqlite(_) | PinnedClient::LibSql(_) | PinnedClient::DuckDb(_) => {
            // There is no function to ask; a second BEGIN is refused inside
            // a transaction and takes no lock outside one.
            match client.batch("BEGIN").await {
                Ok(()) => {
                    client.batch("ROLLBACK").await?;
                    Ok(Ended)
                }
                Err(error) => {
                    let text = error.to_string();
                    if !text.contains("within a transaction") {
                        return if text.contains("aborted") {
                            Ok(Aborted)
                        } else {
                            Err(error)
                        };
                    }
                    Ok(Open)
                }
            }
        }
        PinnedClient::Oracle(_) => client
            .scalar("SELECT DBMS_TRANSACTION.LOCAL_TRANSACTION_ID FROM dual")
            .await
            .map(same),
        // Redshift has no function that tells: what could end the
        // transaction there is refused before the run.
        PinnedClient::Redshift(_) => match client.batch("SELECT 1").await {
            Ok(()) => Ok(Open),
            Err(error) if client.is_gone() => Err(error),
            Err(_) => Ok(Aborted),
        },
        PinnedClient::ClickHouse(_) => Ok(Ended),
    }
}

/// Commit (`Some(true)`) or roll back (`Some(false)`) the single transaction,
/// or roll back what a script without one left open. `Ok(true)` when it had.
/// A [`StudioError::Connection`] says the outcome is not known; after any
/// other error everything that can be rolled back has been.
pub(super) async fn finish(client: &mut PinnedClient, commit: Option<bool>) -> StudioResult<bool> {
    let kind = client.kind();
    match commit {
        Some(true) => {
            let Err(error) = client
                .batch(manual_tx::end_sql(kind, TransactionEnd::Commit))
                .await
            else {
                // On SQL Server a BEGIN of the script's own that it never
                // ended keeps the outer transaction open after the COMMIT.
                return if kind == ConnectionKind::Tds {
                    roll_back_leftover(client).await
                } else {
                    Ok(false)
                };
            };
            // CockroachDB: the data is committed, a schema change is not.
            if error.to_string().contains("committed but") {
                return Err(StudioError::Connection(error.to_string()));
            }
            match client
                .batch(manual_tx::end_sql(kind, TransactionEnd::Rollback))
                .await
            {
                Err(gone) if !already_over(&gone) => Err(StudioError::Connection(format!(
                    "the connection was lost while committing: {error}"
                ))),
                _ => Err(error),
            }
        }
        Some(false) => {
            client
                .batch(manual_tx::end_sql(kind, TransactionEnd::Rollback))
                .await?;
            if let PinnedClient::MySql(c) = client {
                refuse_partial_rollback(c).await?;
            }
            Ok(false)
        }
        None => roll_back_leftover(client).await,
    }
}

/// Roll back a transaction the script itself left open. `Ok(true)` when it
/// had.
async fn roll_back_leftover(client: &mut PinnedClient) -> StudioResult<bool> {
    let rollback = manual_tx::end_sql(client.kind(), TransactionEnd::Rollback);
    if let PinnedClient::Redshift(_) = client {
        // Closing the session rolls back too, and nothing tells whether
        // there was anything open.
        return client.batch(rollback).await.map(|()| false);
    }
    if transaction_state(client, None, true).await? == ScriptTransactionState::Ended {
        return Ok(false);
    }
    client.batch(rollback).await?;
    Ok(true)
}

/// A failed COMMIT that ended the transaction leaves nothing to roll back.
fn already_over(error: &StudioError) -> bool {
    let text = error.to_string();
    text.contains("no transaction is active") || text.contains("TransactionContext Error")
}

/// MySQL answers ROLLBACK with warning 1196 when the transaction changed
/// tables that keep no undo (MyISAM, MEMORY).
async fn refuse_partial_rollback(client: &sqlly_engines::mysql::MySqlClient) -> StudioResult<()> {
    let partial = sqlly_engines::mysql::warning_codes(client)
        .await
        .map_err(|error| StudioError::Connection(error.to_string()))?
        .contains(&1196);
    if !partial {
        return Ok(());
    }
    Err(StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.script_runner.nontransactional_tables",
        "The rollback could not undo everything: the script changed tables that keep no transactions (MyISAM, for example), and those changes stay.",
    )))
}

fn cell_text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null | CellValue::Bytes(_) => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(f) => Some(f.to_string()),
        CellValue::String(s) => Some(s.clone()),
    }
}

impl PinnedClient {
    fn kind(&self) -> ConnectionKind {
        match self {
            Self::Tds(_) => ConnectionKind::Tds,
            Self::Pg(_) => ConnectionKind::PostgresWire,
            Self::MySql(_) => ConnectionKind::MySqlWire,
            Self::Sqlite(_) => ConnectionKind::SqliteFile,
            Self::DuckDb(_) => ConnectionKind::DuckDbFile,
            Self::Oracle(_) => ConnectionKind::OracleNet,
            Self::ClickHouse(_) => ConnectionKind::ClickHouseHttp,
            Self::LibSql(_) => ConnectionKind::HranaHttp,
            Self::Redshift(_) => ConnectionKind::RedshiftWire,
        }
    }

    /// Whether the client knows its connection is closed.
    fn is_gone(&self) -> bool {
        match self {
            Self::Pg(c) => c.is_closed(),
            Self::Redshift(c) => c.is_closed(),
            _ => false,
        }
    }

    /// Run a statement SQLLY wrote itself: no safety policy, no rows.
    pub(super) async fn batch(&mut self, sql: &str) -> StudioResult<()> {
        use sqlly_engines as e;
        match self {
            Self::Tds(c) => e::tds::execute_batch_on_client(c, sql).await,
            Self::Pg(c) => e::pg::execute_batch_on_client(c, sql).await,
            Self::MySql(c) => e::mysql::execute_batch_on_client(c, sql).await,
            Self::Sqlite(c) => e::sqlite::execute_batch_on_client(c, sql).await,
            Self::DuckDb(c) => e::duckdb::execute_batch_on_client(c, sql).await,
            Self::Oracle(c) => e::oracle::execute_batch_on_client(c, sql).await,
            Self::ClickHouse(c) => e::clickhouse::execute_batch_on_client(c, sql).await,
            Self::LibSql(s) => s.execute(sql, &[]).await.map(|_| ()),
            Self::Redshift(c) => e::redshift::execute_batch_on_client(c, sql).await,
        }
    }

    /// The first cell of a one-row read, as text.
    async fn scalar(&mut self, sql: &str) -> StudioResult<Option<String>> {
        use sqlly_engines as e;
        let sets = match self {
            Self::Tds(c) => e::tds::query_rows_on_client(c, sql, &[]).await?,
            Self::Pg(c) => e::pg::query_rows_on_client(c, sql, &[]).await?,
            Self::MySql(c) => e::mysql::query_rows_on_client(c, sql, &[]).await?,
            Self::Sqlite(c) => e::sqlite::query_rows_on_client(c, sql, &[]).await?,
            Self::DuckDb(c) => e::duckdb::query_rows_on_client(c, sql, &[]).await?,
            Self::Oracle(c) => e::oracle::query_rows_on_client(c, sql, &[]).await?,
            Self::ClickHouse(_) | Self::LibSql(_) | Self::Redshift(_) => Vec::new(),
        };
        Ok(sets
            .first()
            .and_then(|set| set.rows.first())
            .and_then(|row| row.first())
            .and_then(cell_text))
    }
}

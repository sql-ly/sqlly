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
use sqlly_intel::query::safety::is_certain_read;

use super::ScriptTransactionState;
use super::TransactionEnd;
use super::manual_tx::{self, PinnedClient, PinnedSessions, SingleTransaction};
use super::producer::{self, CancelSlot};

/// Set right after the single transaction begins on MySQL / MariaDB. A
/// commit removes it, so it says whether that transaction is still the one
/// that is open.
const MARK: &str = "sqlly_script_run";

/// A script's connection, taken out of its slot to run one statement.
pub(super) struct Claimed {
    held: manual_tx::Held,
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
    let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
    if !pinned.follows_use(&key) {
        return Ok(None);
    }
    let lost = pinned.state(&key) == Some(manual_tx::ManualTxState::Lost);
    if !lost && profile.database_type.connection_kind() == ConnectionKind::Tds {
        return Ok(None);
    }
    match pinned.take(&key)? {
        Some(held) => Ok(Some(Claimed { held })),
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
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    use sqlly_engines as e;
    let Claimed { mut held } = claimed;
    let rows = Some(rows_tx);
    // Whether the connection broke, as far as the client itself can tell.
    let mut broken = false;
    let mut cancelled = None;
    let mut probe = events.subscribe();
    let mut not_sent = false;
    let result = match held.client() {
        PinnedClient::Tds(_) => Err(StudioError::Other("pinned client kind mismatch".into())),
        PinnedClient::Pg(c) => {
            producer::register_pg_cancel(cancel_slot, c);
            // PostgreSQL carries out a COMMIT after a failed statement as a
            // rollback, and reports no error. Before it, the server's last
            // answer said that the transaction had failed. The engines that
            // only speak its protocol have not been tried.
            let undone = profile.database_type == DatabaseType::Postgres
                && c.transaction_status() == Some(b'E')
                && crate::script_runner::transaction::is_commit_alone(profile.database_type, sql);
            let result = e::pg::execute_on_client(c, profile, sql, events, rows).await;
            not_sent = producer::warm_attempt_was_silent(&mut probe);
            broken = c.is_closed();
            cancelled = Some(c.was_cancelled());
            match result {
                Ok(()) if undone => Err(manual_tx::rolled_back_instead()),
                result => result,
            }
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
    // One that comes now is meant for this statement, not for the next. One
    // that already went out has either ended this statement or can still hit
    // the next, even the script's COMMIT: then the session is given up, and
    // the script stops.
    let sent = producer::disarm(cancel_slot);
    let error = result.as_ref().err().map(ToString::to_string);
    let late = sent
        && match cancelled {
            Some(arrived) => !arrived,
            None => can_hit_the_next(profile.database_type, error.as_deref()),
        };
    let lost = broken || matches!(&result, Err(error) if is_connection_lost(error));
    match (lost, late) {
        (true, _) => drop(held),
        (false, true) => held.let_go(),
        (false, false) => held.keep(),
    }
    let pooled = matches!(
        profile.database_type.connection_kind(),
        ConnectionKind::PostgresWire | ConnectionKind::MySqlWire
    );
    let no_harm = !pooled || not_sent || is_certain_read(profile.database_type, sql);
    result
        .map(|()| None)
        .map_err(|error| producer::change_unknown_if_lost(error, no_harm))
}

/// Whether a cancel that was sent for a statement can still arrive, after the
/// statement ended with `error`. One request ends one statement, so not when
/// the error says that it did. A time limit of the server's own has another
/// text or number, and is not this.
fn can_hit_the_next(db: DatabaseType, error: Option<&str>) -> bool {
    let error = error.unwrap_or_default();
    let arrived = match db.connection_kind() {
        ConnectionKind::MySqlWire => error.contains("ERROR 1317 ("),
        ConnectionKind::OracleNet => error.contains("ORA-01013"),
        // Always English, and the code also stands for the workload manager.
        ConnectionKind::RedshiftWire => error.contains("cancelled on user's request"),
        // In this process, or addressed to the statement and not to the
        // session. SQL Server and PostgreSQL are asked themselves.
        _ => return false,
    };
    !arrived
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

/// The first words of the statements in `sql`, in lower case. SQL Server needs
/// no separator between statements, so there it is every word.
fn leading_words(sql: &str, db: DatabaseType) -> Vec<String> {
    use sqlly_lang::seclex::{LexEngine, strip_leading_trivia};
    use sqlly_lang::sqlmodel::Dialect;
    let not_in_word = |c: char| !c.is_ascii_alphanumeric() && c != '_';
    let (dialect, lex) = match db.connection_kind() {
        ConnectionKind::MySqlWire => (Dialect::MySql, LexEngine::MySql),
        ConnectionKind::Tds => {
            return sql
                .split(not_in_word)
                .filter(|word| !word.is_empty())
                .map(str::to_ascii_lowercase)
                .collect();
        }
        _ => (Dialect::Postgres, LexEngine::Postgres),
    };
    sqlly_lang::sqllex::split_statements(sql, dialect)
        .into_iter()
        .filter_map(|part| {
            let text = strip_leading_trivia(&sql[part.span.start..part.span.end], lex);
            let mut words = text.split(not_in_word).filter(|word| !word.is_empty());
            let first = words.next()?.to_ascii_lowercase();
            // ROLLBACK TO a savepoint leaves the transaction open.
            if first == "rollback" && words.clone().any(|word| word.eq_ignore_ascii_case("to")) {
                return Some("savepoint".into());
            }
            // MySQL commits before a schema change, but not before one of a
            // temporary table.
            let temporary = matches!(first.as_str(), "create" | "drop")
                && words
                    .take(3)
                    .any(|word| word.eq_ignore_ascii_case("temporary"));
            Some(if temporary { "temporary".into() } else { first })
        })
        .filter(|word| !word.is_empty())
        .collect()
}

/// Whether `sql` holds nothing but reads and row changes. Such a run cannot
/// commit; about any other a broken connection leaves that open. This only
/// words what the user is told, the state itself comes from the server.
pub(super) fn only_changes_rows(sql: &str, db: DatabaseType) -> bool {
    const ROWS: [&str; 10] = [
        "temporary",
        "select",
        "insert",
        "update",
        "delete",
        "merge",
        "with",
        "replace",
        "show",
        "explain",
    ];
    // Part of the transaction, except on MySQL.
    const TRANSACTIONAL: [&str; 9] = [
        "alter", "create", "declare", "drop", "if", "print", "set", "truncate", "waitfor",
    ];
    let words = leading_words(sql, db);
    let harmless = |word: &String| {
        ROWS.contains(&word.as_str())
            || (db.connection_kind() != ConnectionKind::MySqlWire
                && TRANSACTIONAL.contains(&word.as_str()))
    };
    if db.connection_kind() != ConnectionKind::Tds {
        return words.iter().all(harmless);
    }
    // A batch may begin with the name of a procedure.
    let may_commit = ["commit", "rollback", "exec", "execute"];
    words
        .split(|word| word == "go")
        .filter(|batch| !batch.is_empty())
        .all(|batch| batch.first().is_some_and(harmless))
        && !words.iter().any(|word| may_commit.contains(&word.as_str()))
}

/// Whether a run of `sql` counts as one statement. When in doubt it does not:
/// then the user is told of the commit without a number.
fn is_one_statement(sql: &str, db: DatabaseType) -> bool {
    let words = leading_words(sql, db);
    if db.connection_kind() != ConnectionKind::Tds {
        return words.len() <= 1;
    }
    // Every word is in there: a batch needs no separator between statements.
    let begins = |word: &&String| {
        ["insert", "update", "delete", "merge", "exec", "execute"].contains(&word.as_str())
    };
    !words.iter().any(|word| word == "go")
        && words.iter().filter(begins).count() <= 1
        && sqlly_lang::sqllex::split_statements(sql, sqlly_lang::sqlmodel::Dialect::SqlServer).len()
            <= 1
}

/// Whether a transaction that is open after the run is probably another one
/// than before: the server reports only that one is open. For the notice.
fn ends_and_begins(sql: &str, db: DatabaseType) -> bool {
    let ends: &[&str] = match db.connection_kind() {
        ConnectionKind::MySqlWire => &[
            "alter", "analyze", "begin", "commit", "create", "drop", "grant", "optimize", "rename",
            "repair", "revoke", "rollback", "start", "truncate",
        ],
        ConnectionKind::PostgresWire => &["commit", "end", "abort", "rollback"],
        // Told apart by the commits and rollbacks it reports.
        _ => &[],
    };
    leading_words(sql, db)
        .iter()
        .any(|word| ends.contains(&word.as_str()))
}

/// The state of a tab's transaction, from what the server sent with its last
/// answer. It is asked only when that says nothing, which on MySQL is after an
/// error: a question in between would change what `@@ROWCOUNT`, `ROW_COUNT()`
/// or `SHOW WARNINGS` tell the user's next run.
async fn reported_state(client: &mut PinnedClient) -> StudioResult<ScriptTransactionState> {
    use ScriptTransactionState::{Aborted, Ended, Open};
    match client {
        PinnedClient::Tds(c) => Ok(if c.transaction_open() { Open } else { Ended }),
        PinnedClient::Pg(c) => {
            if c.transaction_status().is_none() {
                sqlly_engines::pg::execute_batch_on_client(c, "").await?;
            }
            match c.transaction_status() {
                Some(b'T') => Ok(Open),
                Some(b'E') => Ok(Aborted),
                Some(b'I') => Ok(Ended),
                _ => Err(StudioError::Connection(
                    "the server did not report the transaction".into(),
                )),
            }
        }
        PinnedClient::MySql(c) => {
            let status = match sqlly_engines::mysql::session_status(c).await {
                Some(status) => status,
                None => sqlly_engines::mysql::ask_session_status(c).await?,
            };
            Ok(if status.in_transaction { Open } else { Ended })
        }
        _ => transaction_state(client, None, false).await,
    }
}

/// Puts a tab's session back after a statement, so that the next one is in a
/// transaction again. When a run ended it as asked (its own COMMIT, or a
/// schema change on MySQL) a new one begins; when an error did, it is lost.
pub(super) async fn settle(
    mut held: manual_tx::Held,
    profile: &ConnectionProfile,
    sql: &str,
    failed: bool,
) {
    use ScriptTransactionState::{Aborted, Open, Untraceable};
    if held.script {
        held.keep();
        return;
    }
    // The statement is over: a cancel from now on must not drop the session.
    held.ride_out_cancel();
    let db = profile.database_type;
    if failed || !is_one_statement(sql, db) {
        held.count_unknown();
    }
    let state = reported_state(held.client()).await;
    let committed = held.committed_meanwhile();
    let run = Run {
        failed,
        committed,
        rolled_back: held.rolled_back_meanwhile(),
        may_end: ends_and_begins(sql, db),
        nothing_open: held.nothing_open,
    };
    match &state {
        // What is open now is not saved, whatever the run did before.
        Ok(Open | Aborted | Untraceable) => held.may_save(false),
        _ if db.connection_kind() == ConnectionKind::Tds => held.may_save(committed),
        _ => {}
    }
    match run.leaves(state.ok()) {
        Left::Same => held.keep(),
        Left::Another => held.keep_begun_anew(1),
        Left::InDoubt => held.keep_in_doubt(),
        Left::Aborted => held.keep_aborted(run.may_end),
        Left::NothingAsBefore => held.keep_with_nothing_open(),
        Left::Nothing => begin_anew(held, sql, db).await,
        Left::Lost => {}
    }
}

/// What is known of a run in a tab's transaction once it is over.
#[derive(Debug, Clone, Copy, Default)]
struct Run {
    failed: bool,
    /// SQL Server reported a commit during the run, or a rollback.
    committed: bool,
    rolled_back: bool,
    /// See [`ends_and_begins`].
    may_end: bool,
    /// No transaction was open before it.
    nothing_open: bool,
}

/// What a run leaves the tab with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Left {
    /// The transaction there was, with one more statement in it.
    Same,
    /// Another one, holding only what this run did after it began.
    Another,
    /// One of the two; how far the run came is not known.
    InDoubt,
    /// One that can only be rolled back.
    Aborted,
    /// None, and there was none before.
    NothingAsBefore,
    /// None: the run ended it as asked, and the next one may begin.
    Nothing,
    /// None, and the user did not ask for that.
    Lost,
}

impl Run {
    fn leaves(self, state: Option<ScriptTransactionState>) -> Left {
        use ScriptTransactionState::{Aborted, Ended, Open, Untraceable};
        match state {
            // PostgreSQL: "COMMIT; BEGIN; <error>" has saved what was before it.
            Some(Aborted) => Left::Aborted,
            Some(Open | Untraceable) if self.committed || self.rolled_back => Left::Another,
            Some(Open | Untraceable) if self.may_end && self.failed => Left::InDoubt,
            Some(Open | Untraceable) if self.may_end => Left::Another,
            Some(Open | Untraceable) => Left::Same,
            Some(Ended) if self.nothing_open && self.failed => Left::NothingAsBefore,
            Some(Ended) if !self.failed => Left::Nothing,
            Some(Ended) | None => Left::Lost,
        }
    }
}

async fn begin_anew(mut held: manual_tx::Held, sql: &str, db: DatabaseType) {
    let was_open = !held.nothing_open || ends_and_begins(sql, db);
    if let PinnedClient::MySql(c) = held.client() {
        // The next statement begins one, unless the user set autocommit.
        let autocommit = sqlly_engines::mysql::session_status(c)
            .await
            .is_none_or(|status| status.autocommit);
        if autocommit && held.client().batch("SET autocommit = 0").await.is_err() {
            return;
        }
        held.keep_after_end(was_open);
        return;
    }
    let begin = match held.client().kind() {
        // The settings of the session are the user's by now.
        ConnectionKind::Tds => "BEGIN TRANSACTION",
        kind => manual_tx::begin_sql(kind),
    };
    if held.client().batch(begin).await.is_ok() {
        held.keep_begun_anew(0);
    }
}

/// Begins a tab's transaction. Returns whether autocommit has to be switched
/// on again before the client goes back to its pool.
pub(super) async fn begin_manual(
    client: &mut PinnedClient,
    profile: &ConnectionProfile,
) -> StudioResult<bool> {
    let db = profile.database_type;
    let mut restore = false;
    match client {
        PinnedClient::Pg(c) if db == DatabaseType::CockroachDb => {
            // As in `begin`: DDL would commit the transaction.
            let off = "SET autocommit_before_ddl = off";
            let _ = sqlly_engines::pg::execute_batch_on_client(c, off).await;
        }
        PinnedClient::MySql(c) => {
            // What follows a schema change in the same run would otherwise be
            // committed at once.
            restore = sqlly_engines::mysql::ask_session_status(c)
                .await?
                .autocommit;
            sqlly_engines::mysql::execute_batch_on_client(c, "SET autocommit = 0").await?;
        }
        _ => {}
    }
    client
        .batch(manual_tx::begin_sql(db.connection_kind()))
        .await?;
    // A tab's own connection may still have SHOWPLAN or NOEXEC on.
    if !matches!(client, PinnedClient::MySql(_))
        && !matches!(
            reported_state(client).await,
            Ok(ScriptTransactionState::Open)
        )
    {
        return Err(manual_tx::begin_not_carried_out());
    }
    Ok(restore)
}

/// What becomes of the connection after a Commit or Rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum After {
    /// Nothing is open on it: it can go back to its pool.
    Clean,
    /// The transaction is still open, with all its changes.
    StillOpen,
    /// To be closed; the server rolls back what it had open.
    Close,
}

/// COMMIT or ROLLBACK a tab's transaction. `Ok` after a commit means that the
/// server confirmed it; `false` when no transaction was open.
pub(super) async fn end_manual(
    client: &mut PinnedClient,
    end: TransactionEnd,
    nothing_open: bool,
    in_doubt: bool,
) -> (StudioResult<bool>, After) {
    use ScriptTransactionState::{Aborted, Ended, Open, Untraceable};
    let kind = client.kind();
    let roll_back = manual_tx::end_sql(kind, TransactionEnd::Rollback);
    if end == TransactionEnd::Rollback {
        let was_open = !nothing_open || !matches!(reported_state(client).await, Ok(Ended));
        // Without an answer the connection is closed, which rolls back too.
        if client.batch(roll_back).await.is_err() {
            return (Ok(was_open), After::Close);
        }
        if let PinnedClient::MySql(c) = client
            && let Err(partial) = refuse_partial_rollback(c).await
        {
            return (Err(partial), After::Close);
        }
        let after = match reported_state(client).await {
            Ok(Ended) => After::Clean,
            _ => After::Close,
        };
        return (Ok(was_open), after);
    }
    // Asked first: SQL Server and MySQL accept a COMMIT with nothing open,
    // and PostgreSQL answers it with a rollback when a statement had failed.
    // The reported state alone does not tell that the connection has died.
    let mut state = reported_state(client).await;
    if !matches!(state, Ok(Aborted)) {
        state = match client.batch("SELECT 1").await {
            Ok(()) => reported_state(client).await,
            Err(error) => Err(error),
        };
    }
    match state {
        Err(_) if in_doubt => return (Err(manual_tx::transaction_unsure()), After::Close),
        Err(_) => return (Err(manual_tx::nothing_committed()), After::Close),
        Ok(Ended) if nothing_open => return (Ok(false), After::Clean),
        Ok(Ended) => return (Err(manual_tx::no_open_transaction()), After::Clean),
        Ok(Aborted) => {
            let _ = client.batch(roll_back).await;
            let told = if in_doubt {
                manual_tx::rest_rolled_back()
            } else {
                manual_tx::rolled_back_instead()
            };
            return (Err(told), After::Close);
        }
        Ok(Open | Untraceable) => {}
    }
    let commit = match kind {
        // A BEGIN of the user's own makes one COMMIT only count down.
        ConnectionKind::Tds => {
            "BEGIN TRY WHILE @@TRANCOUNT > 0 COMMIT TRANSACTION; END TRY BEGIN CATCH THROW; END CATCH"
        }
        kind => manual_tx::end_sql(kind, end),
    };
    let Err(error) = client.batch(commit).await else {
        return after_accepted_commit(reported_state(client).await.ok());
    };
    // A server that still answers has refused the COMMIT; one that does not
    // may have carried it out.
    if client.batch("SELECT 1").await.is_err() {
        return (Err(manual_tx::commit_unknown(&error)), After::Close);
    }
    match reported_state(client).await {
        Ok(Open) => (Err(error), After::StillOpen),
        _ => (Err(error), After::Close),
    }
}

/// The server took the COMMIT without an error; `state` is what it reports
/// now, if anything. "Committed" needs both.
fn after_accepted_commit(state: Option<ScriptTransactionState>) -> (StudioResult<bool>, After) {
    use ScriptTransactionState::{Aborted, Ended, Open, Untraceable};
    match state {
        // Compiled only (SHOWPLAN), or parsed only.
        Some(Open | Untraceable | Aborted) => {
            (Err(manual_tx::commit_not_carried_out()), After::StillOpen)
        }
        Some(Ended) => (Ok(true), After::Clean),
        None => (Ok(true), After::Close),
    }
}

/// Whether the connection of a transaction that is over can go back to the
/// tab, where every statement is committed at once. `autocommit_is_back` is
/// `None` when the transaction never switched it off.
pub(super) fn can_be_reused(
    after: After,
    db: DatabaseType,
    autocommit_is_back: Option<bool>,
) -> bool {
    after == After::Clean
        // CockroachDB: a setting of ours is still on it.
        && db != DatabaseType::CockroachDb
        && autocommit_is_back != Some(false)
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

#[cfg(test)]
mod manual_tests {
    use super::*;

    #[test]
    fn only_runs_that_cannot_commit_are_called_undone() {
        use DatabaseType::{MySql, Postgres, SqlServer};
        for (sql, db, expected) in [
            ("INSERT INTO t VALUES (1)", MySql, true),
            ("-- x\nUPDATE t SET a = 1; SELECT 1", MySql, true),
            (
                "INSERT INTO t VALUES (1); ALTER TABLE t ADD b int",
                MySql,
                false,
            ),
            ("SET autocommit = 1", MySql, false),
            ("ALTER TABLE t ADD b int", Postgres, true),
            ("INSERT INTO t VALUES (1); COMMIT", Postgres, false),
            ("CALL p()", Postgres, false),
            ("WAITFOR DELAY '00:00:30'", SqlServer, true),
            ("UPDATE t SET a = 1 COMMIT", SqlServer, false),
            ("INSERT INTO t EXEC p", SqlServer, false),
            ("p 1", SqlServer, false),
            ("SELECT 1\nGO\np 1", SqlServer, false),
            ("SELECT 1\nGO\nUPDATE t SET a = 1", SqlServer, true),
            ("CREATE TEMPORARY TABLE x (a int)", MySql, true),
        ] {
            assert_eq!(only_changes_rows(sql, db), expected, "{db:?}: {sql}");
        }
        assert!(ends_and_begins(
            "ALTER TABLE t ADD b int; INSERT INTO t VALUES (1)",
            MySql
        ));
        assert!(!ends_and_begins("INSERT INTO t VALUES (1)", MySql));
        assert!(ends_and_begins("DROP TABLE IF EXISTS t", MySql));
        for temporary in [
            "CREATE TEMPORARY TABLE x (a int)",
            "/* x */ CREATE OR REPLACE TEMPORARY TABLE x (a int)",
            "drop temporary table if exists x",
        ] {
            assert!(!ends_and_begins(temporary, MySql), "{temporary}");
        }
        assert!(ends_and_begins("COMMIT; BEGIN", Postgres));
        for db in [Postgres, MySql] {
            assert!(ends_and_begins("ROLLBACK; INSERT INTO t VALUES (1)", db));
            assert!(!ends_and_begins("ROLLBACK TO SAVEPOINT a", db));
            assert!(!ends_and_begins("rollback work to a", db));
        }
        assert!(!ends_and_begins("ALTER TABLE t ADD b int", Postgres));
    }

    #[test]
    fn each_transaction_has_a_session_of_its_own() {
        let first = manual_tx::transaction_session("tab-1");
        assert_ne!(first, manual_tx::transaction_session("tab-1"));
        assert_eq!(manual_tx::home_lane(&first), "tab-1");
        assert_eq!(manual_tx::home_lane("tab-1"), "tab-1");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::manual_tx::{ManualTxNotes, ManualTxState, PinnedSessions};
    use ScriptTransactionState::{Aborted, Ended, Open};

    #[test]
    fn a_commit_counts_only_when_the_server_has_nothing_open_any_more() {
        let (told, after) = after_accepted_commit(Some(Ended));
        assert!(matches!(told, Ok(true)));
        assert_eq!(after, After::Clean);
        for still in [Open, Aborted] {
            let (told, after) = after_accepted_commit(Some(still));
            assert!(told.is_err());
            assert_eq!(after, After::StillOpen, "with all its changes");
        }
        let (_, after) = after_accepted_commit(None);
        assert_eq!(after, After::Close, "never to be used again");
    }

    #[test]
    fn a_connection_without_autocommit_never_gets_back_to_the_tab() {
        let mysql = DatabaseType::MySql;
        assert!(can_be_reused(After::Clean, mysql, None));
        assert!(can_be_reused(After::Clean, mysql, Some(true)));
        assert!(!can_be_reused(After::Clean, mysql, Some(false)));
        assert!(!can_be_reused(After::Close, mysql, Some(true)));
        assert!(!can_be_reused(After::StillOpen, mysql, None));
        assert!(!can_be_reused(
            After::Clean,
            DatabaseType::CockroachDb,
            None
        ));
    }

    #[test]
    fn what_a_run_leaves_comes_from_the_server_first() {
        let run = Run::default();
        let failed = Run {
            failed: true,
            ..run
        };
        assert_eq!(run.leaves(Some(Open)), Left::Same);
        assert_eq!(failed.leaves(Some(Open)), Left::Same);
        assert_eq!(run.leaves(Some(Ended)), Left::Nothing);
        assert_eq!(failed.leaves(Some(Ended)), Left::Lost);
        assert_eq!(run.leaves(None), Left::Lost);
        assert_eq!(failed.leaves(Some(Aborted)), Left::Aborted);
        // What was counted before is not in the transaction that is open now.
        for ended in [
            Run {
                committed: true,
                ..run
            },
            Run {
                rolled_back: true,
                ..run
            },
            Run {
                rolled_back: true,
                ..failed
            },
        ] {
            assert_eq!(ended.leaves(Some(Open)), Left::Another, "{ended:?}");
        }
        let may_end = Run {
            may_end: true,
            ..run
        };
        assert_eq!(may_end.leaves(Some(Open)), Left::Another);
        let unclear = Run {
            may_end: true,
            ..failed
        };
        assert_eq!(unclear.leaves(Some(Open)), Left::InDoubt);
        let nothing = Run {
            nothing_open: true,
            ..failed
        };
        assert_eq!(nothing.leaves(Some(Ended)), Left::NothingAsBefore);
    }

    #[test]
    fn only_a_single_statement_is_counted_as_one() {
        for (sql, db, one) in [
            (
                "INSERT INTO a SELECT * FROM b",
                DatabaseType::SqlServer,
                true,
            ),
            ("INSERT INTO a VALUES (1);", DatabaseType::SqlServer, true),
            // No separator needed there.
            (
                "INSERT INTO a VALUES (1) DELETE FROM b",
                DatabaseType::SqlServer,
                false,
            ),
            (
                "UPDATE a SET b = 1\nGO\nSELECT 1",
                DatabaseType::SqlServer,
                false,
            ),
            ("DELETE FROM a", DatabaseType::Postgres, true),
            (
                "DELETE FROM a; DELETE FROM b",
                DatabaseType::Postgres,
                false,
            ),
            ("DELETE FROM a; DELETE FROM b;", DatabaseType::MySql, false),
        ] {
            assert_eq!(is_one_statement(sql, db), one, "{sql}");
        }
    }

    /// Settles runs in a real transaction, with SQLite for the server.
    async fn after_runs(runs: &[(&str, bool)]) -> (Option<ManualTxState>, ManualTxNotes) {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            ":memory:",
            "",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Sqlite;
        let client = sqlly_engines::sqlite::open_client(&profile).await;
        let mut client = PinnedClient::Sqlite(client.expect("opens"));
        client.batch("BEGIN").await.expect("begins");
        let pinned = PinnedSessions::default();
        pinned.open("k".into(), client, "home".into());
        for (sql, failed) in runs {
            let held = pinned.take("k").unwrap().expect("open");
            settle(held, &profile, sql, *failed).await;
        }
        (pinned.state("k"), pinned.notes("k"))
    }

    #[tokio::test]
    async fn a_failed_run_stays_part_of_the_transaction() {
        let (state, notes) = after_runs(&[("INSERT INTO a VALUES (1)", false)]).await;
        assert_eq!(state, Some(ManualTxState::Open { statements: 1 }));
        assert!(!notes.uncounted);
        // It may have changed something before it failed: it is pending like
        // the others, but nobody can say how much there is to commit.
        let failed = [("INSERT INTO a VALUES (1)", false), ("SELECT 1", true)];
        let (state, notes) = after_runs(&failed).await;
        assert_eq!(state, Some(ManualTxState::Open { statements: 2 }));
        assert!(notes.uncounted);
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    #[test]
    fn only_the_cancel_itself_counts_as_arrived() {
        use DatabaseType::{MariaDb, MySql, Oracle, Redshift, Sqlite};
        for (db, message, arrived) in [
            (
                MySql,
                "ERROR 1317 (70100): Query execution was interrupted",
                true,
            ),
            (
                MySql,
                "ERROR 1317 (70100): Ausführung der Abfrage wurde unterbrochen",
                true,
            ),
            (
                MySql,
                "ERROR 3024 (HY000): Query execution was interrupted, maximum statement execution time exceeded",
                false,
            ),
            (
                MariaDb,
                "ERROR 1969 (70100): Query execution was interrupted (max_statement_time exceeded)",
                false,
            ),
            (Oracle, "ORA-01013: user requested cancel", true),
            (Oracle, "ORA-00001: unique constraint violated", false),
            (Redshift, "Query (760705) cancelled on user's request", true),
            (
                Redshift,
                "Query (760705) cancelled by WLM abort action",
                false,
            ),
        ] {
            let late = can_hit_the_next(db, Some(message));
            assert_eq!(late, !arrived, "{db:?} {message}");
        }
        // Ended without an error, just before the request arrived.
        for db in [MySql, MariaDb, Oracle, Redshift] {
            assert!(can_hit_the_next(db, None), "{db:?}");
        }
        assert!(!can_hit_the_next(Sqlite, None));
    }
}

//! The query producer: opens (or checks out) the right native driver for a
//! profile's engine and streams the query onto the `EventBus` + `RowChannel`
//! pair the drain loop consumes. Also owns the server-side cancel plumbing
//! ([`CancelHook`] / [`CancelSlot`]) and the statement-timeout race.

#![allow(clippy::too_many_arguments)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sqlly_core::{ConnectionProfile, EventBus, EventSubscription, StudioError, StudioResult};

use crate::query::manual_tx::{self, PinnedClient};
use crate::tds_pool::{MySqlPool, PgPool, TdsPool};

/// A backend-specific server-side cancel action, registered by the producer
/// once its client is open. Invoked (at most once) by `cancel()` before the
/// producer task is aborted, so the server stops the statement instead of
/// just this process abandoning the socket. Backends without a server-side
/// cancel simply never register (all four native backends register one:
/// TDS `KILL <spid>`, PostgreSQL wire cancel, MySQL `KILL QUERY`, SQLite
/// `interrupt`).
pub type CancelHook = Box<dyn FnOnce() + Send>;

/// Shared slot the producer publishes its cancel hook into. Public so hosts
/// that drive [`run_query_producer`] directly (the CLI engine) can fire the
/// server-side cancel before aborting the producer task.
pub type CancelSlot = Arc<Mutex<Option<CancelHook>>>;

/// Open the right driver for the profile's engine and stream the query.
/// One arm per truly distinct connection kind: TDS (`sqlly-tds`),
/// PostgreSQL wire (`sqlly-pg`), MySQL wire (`sqlly-mysql`), and in-process
/// SQLite (`sqlly-sqlite`). Engines without a native driver yet fail with a
/// clear capability error instead of a protocol mismatch.
///
/// The TDS arm runs on the warm pool: it checks out the lane's idle client
/// (opening fresh on a miss), checks the client back in on clean completion,
/// and drops it on any error — an errored or aborted TDS stream is in an
/// indeterminate state and must never be reused (see
/// [`sqlly_engines::tds::execute_on_client`]). A warm client whose run fails
/// *before any event was published* AND whose driver reports the connection
/// as lost before the server answered (see
/// [`sqlly_engines::driver::connection_lost`]) is stale, so the run is retried
/// once on a fresh connection. A server error (permission denied, syntax, a
/// constraint, a deadlock) is never retried, even when it produced no
/// event: the server may have run part of the batch, and the fresh
/// connection would lack the lane's session state (`SET ROLE`,
/// `EXECUTE AS`, temp tables, `USE`). Once an event has been emitted there is
/// no retry either.
/// Returns the first batch-level SQL error, when the drivers surface one
/// out-of-band (TDS). Callers that only consume the event stream can ignore
/// it; the CLI engine uses it to pick its terminal frame.
///
/// When the profile carries a statement timeout, the whole run races a
/// deadline: on expiry the registered server-side cancel fires (KILL / wire
/// cancel / KILL QUERY / interrupt), the producer gets a short grace period to
/// unwind, and the result is a typed [`StudioError::QueryTimeout`].
///
/// [`StudioError::QueryTimeout`]: sqlly_core::StudioError::QueryTimeout
#[allow(clippy::too_many_arguments)] // two call sites; a params struct would just relocate the list
pub async fn run_query_producer(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    pool: &TdsPool,
    pg_pool: &PgPool,
    mysql_pool: &MySqlPool,
    session: Option<&str>,
    cancel_slot: &CancelSlot,
    exact_values: bool,
) -> StudioResult<Option<String>> {
    let pinned = manual_tx::PinnedSessions::default();
    run_query_producer_with_pinned(
        profile,
        sql,
        events,
        rows_tx,
        pool,
        pg_pool,
        mysql_pool,
        session,
        &pinned,
        cancel_slot,
        exact_values,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_query_producer_with_pinned(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    pool: &TdsPool,
    pg_pool: &PgPool,
    mysql_pool: &MySqlPool,
    session: Option<&str>,
    pinned: &manual_tx::PinnedSessions,
    cancel_slot: &CancelSlot,
    exact_values: bool,
) -> StudioResult<Option<String>> {
    let run = run_query_producer_unlimited(
        profile,
        sql,
        events,
        rows_tx,
        pool,
        pg_pool,
        mysql_pool,
        session,
        pinned,
        cancel_slot,
        exact_values,
    );
    let Some(limit) = profile.statement_timeout() else {
        return run.await;
    };
    tokio::pin!(run);
    tokio::select! {
        result = &mut run => result,
        _ = tokio::time::sleep(limit) => {
            // Stop the statement on the server, then give the producer a short
            // grace period to unwind through its normal error path (so the
            // client is dropped/checked-in by its own rules). Whatever it
            // reports is superseded by the typed timeout.
            if let Some(hook) = cancel_slot.lock().expect("cancel slot poisoned").take() {
                hook();
            }
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), &mut run).await;
            Err(sqlly_core::StudioError::QueryTimeout(limit))
        }
    }
}

/// Engine dispatch: one helper per connection kind, no timeout race.
#[allow(clippy::too_many_arguments)]
async fn run_query_producer_unlimited(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    pool: &TdsPool,
    pg_pool: &PgPool,
    mysql_pool: &MySqlPool,
    session: Option<&str>,
    pinned: &manual_tx::PinnedSessions,
    cancel_slot: &CancelSlot,
    exact_values: bool,
) -> StudioResult<Option<String>> {
    use sqlly_core::ConnectionKind;
    crate::cloud_auth::warehouse::require_driver(profile.database_type)?;
    if let Some(claimed) = super::script_session::claim(session, profile, pinned)? {
        return super::script_session::run(
            claimed,
            profile,
            sql,
            events,
            rows_tx,
            pinned,
            cancel_slot,
        )
        .await;
    }
    match profile.database_type.connection_kind() {
        ConnectionKind::Tds => {
            run_tds_query(
                profile,
                sql,
                events,
                rows_tx,
                pool,
                session,
                pinned,
                cancel_slot,
            )
            .await
        }
        ConnectionKind::PostgresWire => {
            run_pg_query(
                profile,
                sql,
                events,
                rows_tx,
                pg_pool,
                session,
                pinned,
                cancel_slot,
            )
            .await
        }
        ConnectionKind::MySqlWire => {
            run_mysql_query(
                profile,
                sql,
                events,
                rows_tx,
                mysql_pool,
                session,
                pinned,
                cancel_slot,
            )
            .await
        }
        ConnectionKind::SqliteFile => {
            run_sqlite_query(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::DuckDbFile => {
            run_duckdb_query(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::LanceLocal => {
            // Type-erased: DataFusion's futures nest so deeply that inlining
            // them here overflows rustc's query depth in optimized builds.
            futures::FutureExt::boxed(run_lance_query(profile, sql, events, rows_tx, cancel_slot))
                .await
        }
        ConnectionKind::ClickHouseHttp => {
            run_clickhouse_query(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::OracleNet => {
            run_oracle_query(profile, sql, events, rows_tx, cancel_slot, exact_values).await
        }
        ConnectionKind::HranaHttp => {
            run_libsql_query(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::Resp => run_redis_query(profile, sql, events, rows_tx, cancel_slot).await,
        ConnectionKind::KustoHttp => {
            run_kusto_query(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::SnowflakeHttp => {
            super::warehouse::run_snowflake(profile, sql, events, rows_tx, session, cancel_slot)
                .await
        }
        ConnectionKind::BigQueryHttp => {
            super::warehouse::run_bigquery(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::DatabricksHttp => {
            super::warehouse::run_databricks(profile, sql, events, rows_tx, cancel_slot).await
        }
        ConnectionKind::RedshiftWire => {
            super::warehouse::run_redshift(
                profile,
                sql,
                events,
                rows_tx,
                pg_pool,
                session,
                cancel_slot,
            )
            .await
        }
        other => Err(sqlly_core::StudioError::CapabilityNotSupported(format!(
            "no driver yet for {} ({other:?} connections)",
            profile.database_type.display_name()
        ))),
    }
}

/// The stale-warm retry contract shared by every pooled backend. A warm run
/// may be repeated on a fresh connection only when both hold:
///
/// - the probe subscription, created BEFORE the warm attempt, saw zero
///   events (the run produced nothing anyone could have seen), and
/// - the driver classified the failure as the connection being gone before
///   the server answered ([`sqlly_engines::driver::is_connection_lost`]).
///
/// Zero events alone is not enough: a MySQL server error on the batch's
/// first statement also arrives before any event, and rerunning it on a
/// fresh connection repeats work that reached the server, under a session
/// without the lane's `SET ROLE` / `EXECUTE AS` / temp tables / `USE`.
pub(super) fn warm_failure_is_retryable(
    probe: &mut EventSubscription,
    error: &StudioError,
) -> bool {
    warm_attempt_was_silent(probe) && sqlly_engines::driver::is_connection_lost(error)
}

/// Whether the attempt watched by `probe` (subscribed before it started)
/// published no event at all.
fn warm_attempt_was_silent(probe: &mut EventSubscription) -> bool {
    matches!(
        probe.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    )
}

fn pinned_pool_key(session: &str, profile: &ConnectionProfile) -> String {
    TdsPool::pool_key(Some(session), profile)
}

async fn run_on_pinned_tds(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    key: &str,
    pinned: &manual_tx::PinnedSessions,
    mut client: PinnedClient,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let PinnedClient::Tds(ref mut warm) = client else {
        return Err(sqlly_core::StudioError::Other(
            "pinned client kind mismatch".to_string(),
        ));
    };
    let mut probe = events.subscribe();
    if warm.idle_for() < WARM_TDS_LIVENESS_PROBE_INTERVAL
        && let Some(handle) = warm.cached_cancel_handle(profile)
    {
        register_tds_cancel(cancel_slot, handle);
    } else {
        match sqlly_engines::tds::cancel_handle(warm, profile).await {
            Ok(handle) => register_tds_cancel(cancel_slot, handle),
            Err(error) => tracing::debug!(%error, "sql server cancel handle unavailable"),
        }
    }
    match sqlly_engines::tds::execute_on_client_keep_transaction(
        warm,
        profile,
        sql,
        events,
        Some(rows_tx),
    )
    .await
    {
        Ok(outcome) => {
            // A script's session follows its `USE`; any other pinned client
            // that changed database no longer matches its key.
            let discard = if pinned.follows_use(key) {
                outcome.database_confirmation_failed || outcome.session_dirty
            } else {
                outcome.should_discard_client()
            };
            if discard {
                pinned.mark_lost(key);
            } else {
                pinned.put_back(key, client);
            }
            Ok(outcome.first_error)
        }
        // Server errors come back inside `Ok`; an `Err` that left nothing on
        // the wire is a client-side refusal (an empty query), and the session
        // is untouched.
        Err(err)
            if !sqlly_engines::driver::is_connection_lost(&err)
                && warm_attempt_was_silent(&mut probe) =>
        {
            pinned.put_back(key, client);
            Err(err)
        }
        // Any other failure is the socket or the protocol stream breaking:
        // the client is in an unknown state and its transaction is gone.
        Err(err) => {
            pinned.mark_lost(key);
            Err(err)
        }
    }
}

async fn run_on_pinned_pg(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    key: &str,
    pinned: &manual_tx::PinnedSessions,
    client: PinnedClient,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let PinnedClient::Pg(ref warm) = client else {
        return Err(sqlly_core::StudioError::Other(
            "pinned client kind mismatch".to_string(),
        ));
    };
    register_pg_cancel(cancel_slot, warm);
    match sqlly_engines::pg::execute_on_client(warm, profile, sql, events, Some(rows_tx)).await {
        Ok(()) => {
            pinned.put_back(key, client);
            Ok(None)
        }
        // The session ended under the transaction (terminated, socket gone).
        Err(err) if sqlly_engines::driver::is_connection_lost(&err) || warm.is_closed() => {
            pinned.mark_lost(key);
            Err(err)
        }
        // A server error (or a policy refusal) leaves the session and its
        // transaction in place for the user to roll back or retry.
        Err(err) => {
            pinned.put_back(key, client);
            Err(err)
        }
    }
}

async fn run_on_pinned_mysql(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    key: &str,
    pinned: &manual_tx::PinnedSessions,
    client: PinnedClient,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let PinnedClient::MySql(ref warm) = client else {
        return Err(sqlly_core::StudioError::Other(
            "pinned client kind mismatch".to_string(),
        ));
    };
    register_mysql_cancel(warm, profile, cancel_slot).await;
    match sqlly_engines::mysql::execute_on_client(warm, profile, sql, events, Some(rows_tx)).await {
        Ok(outcome) => {
            if outcome.should_discard_client() {
                pinned.mark_lost(key);
            } else {
                pinned.put_back(key, client);
            }
            Ok(None)
        }
        // The session ended under the transaction. A server error on the
        // first statement (permission denied, syntax) is not this: the
        // session and its transaction are still there.
        Err(err) if sqlly_engines::driver::is_connection_lost(&err) || warm.is_closed() => {
            pinned.mark_lost(key);
            Err(err)
        }
        // `USE other; SELECT * FROM missing` fails after the USE has already
        // moved the session; keeping it would run the tab's later statements
        // in `other` while the tab still names the profile's database.
        Err(err) if warm.left_profile_database() => {
            pinned.mark_lost(key);
            Err(err)
        }
        Err(err) => {
            pinned.put_back(key, client);
            Err(err)
        }
    }
}

/// Stores a TDS `KILL <spid>` hook (fired from a short side connection —
/// tiberius exposes no Attention signal) into the shared cancel slot.
/// Registration is best-effort — without the KILL permission the request
/// fails at cancel time and the run degrades to client-side cancel only.
pub fn register_tds_cancel(cancel_slot: &CancelSlot, handle: sqlly_engines::tds::TdsCancelHandle) {
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
        tokio::spawn(async move {
            if let Err(error) = handle.cancel().await {
                tracing::debug!(%error, "sql server cancel request failed");
            }
        });
    }));
}

/// How long a warm SQL Server client gets to answer the `SELECT @@SPID`
/// probe. A healthy server answers in milliseconds; a client whose network
/// went away (Wi-Fi switch, VPN reconnect, sleep) never answers, and without
/// a bound the query would wait on it until the operating system gave up on
/// the socket, minutes later. Past this, the client is dropped and the query
/// opens a fresh connection.
const WARM_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a warm SQL Server client may sit idle before we re-run the
/// `SELECT @@SPID` liveness probe on checkout. Within this window we already
/// know the session's immutable `@@SPID` from the initial probe, so skipping
/// the round-trip saves a full RTT on every warm query; if the socket somehow
/// died during that brief window, `run_tds_query`'s stale-warm retry catches
/// it cleanly before any event is published.
const WARM_TDS_LIVENESS_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Runs a warm-client probe, failing it once `limit` passes (the caller
/// passes [`WARM_PROBE_TIMEOUT`]).
async fn within_warm_probe_timeout<T>(
    limit: std::time::Duration,
    probe: impl std::future::Future<Output = StudioResult<T>>,
) -> StudioResult<T> {
    match tokio::time::timeout(limit, probe).await {
        Ok(result) => result,
        Err(_) => {
            let seconds = limit.as_secs_f64().to_string();
            Err(sqlly_core::StudioError::ConnectionMessage(
                sqlly_core::DisplayMessage::new(
                    "services.query.errors.pooled_connection_timeout",
                    format!(
                        "Connection error: the pooled connection did not answer within {seconds} seconds"
                    ),
                )
                .with_arg("seconds", seconds),
            ))
        }
    }
}

/// Checks out the lane's warm TDS client and runs the sub-millisecond
/// `@@SPID` probe, which doubles as a liveness check: a warm client that
/// fails it is stale before any of the user's SQL ran, so it is dropped here
/// and the caller's fresh path takes over. On success the cancel hook is
/// already registered.
async fn checkout_probed_tds_client(
    pool: &TdsPool,
    key: &str,
    profile: &ConnectionProfile,
    cancel_slot: &CancelSlot,
) -> Option<sqlly_engines::tds::TdsClient> {
    let mut warm = pool.checkout(key)?;
    if warm.idle_for() < WARM_TDS_LIVENESS_PROBE_INTERVAL
        && let Some(handle) = warm.cached_cancel_handle(profile)
    {
        register_tds_cancel(cancel_slot, handle);
        return Some(warm);
    }
    match within_warm_probe_timeout(
        WARM_PROBE_TIMEOUT,
        sqlly_engines::tds::cancel_handle(&mut warm, profile),
    )
    .await
    {
        Ok(handle) => {
            register_tds_cancel(cancel_slot, handle);
            Some(warm)
        }
        Err(error) => {
            tracing::debug!(
                %error,
                "warm TDS client failed the spid probe; opening fresh"
            );
            None
        }
    }
}

/// Opens a fresh TDS connection (logging the connect latency under
/// `log_label`), registers the server-side cancel hook, streams the query,
/// and checks the client back into the pool on a clean, non-discarding
/// completion.
#[allow(clippy::too_many_arguments)] // the producer's own streaming context, threaded through
async fn execute_tds_on_fresh_client(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    pool: &TdsPool,
    key: String,
    session: Option<&str>,
    cancel_slot: &CancelSlot,
    log_label: &str,
) -> StudioResult<Option<String>> {
    let connect_started = std::time::Instant::now();
    let mut client = sqlly_engines::tds::open_client(profile).await?;
    tracing::debug!(
        connect_ms = connect_started.elapsed().as_millis(),
        lane = session.unwrap_or("default"),
        "{log_label}"
    );
    match sqlly_engines::tds::cancel_handle(&mut client, profile).await {
        Ok(handle) => register_tds_cancel(cancel_slot, handle),
        Err(error) => tracing::debug!(%error, "sql server cancel handle unavailable"),
    }
    let result =
        sqlly_engines::tds::execute_on_client(&mut client, profile, sql, events, Some(rows_tx))
            .await;
    if let Ok(outcome) = &result
        && !outcome.should_discard_client()
    {
        pool.checkin(key, client);
    }
    result.map(|outcome| outcome.first_error)
}

/// TDS arm: warm-pool checkout with the spid probe, one stale-warm retry on
/// a provably pre-execution failure, fresh connection otherwise. A clean
/// completion checks the client back in unless a `USE` changed the live
/// database (the client no longer matches its pool key).
#[allow(clippy::too_many_arguments)]
async fn run_tds_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    pool: &TdsPool,
    session: Option<&str>,
    pinned: &manual_tx::PinnedSessions,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    if let Some(session) = session {
        let key = pinned_pool_key(session, profile);
        if let Some(client) = pinned.take(&key)? {
            return run_on_pinned_tds(
                profile,
                sql,
                events,
                rows_tx,
                &key,
                pinned,
                client,
                cancel_slot,
            )
            .await;
        }
    }
    let key = TdsPool::pool_key(session, profile);
    let warm = checkout_probed_tds_client(pool, &key, profile, cancel_slot).await;
    if let Some(mut warm) = warm {
        // Probe subscription created BEFORE execution: any event the
        // warm attempt publishes lands here (see
        // `warm_failure_is_retryable`).
        let mut probe = events.subscribe();
        match sqlly_engines::tds::execute_on_client(&mut warm, profile, sql, events, Some(rows_tx))
            .await
        {
            Ok(outcome) => {
                // A `USE` changed the live database, so this client no
                // longer matches its pool key — discard it and let the
                // next query reopen at the new database.
                if !outcome.should_discard_client() {
                    pool.checkin(key, warm);
                }
                return Ok(outcome.first_error);
            }
            Err(err) if warm_failure_is_retryable(&mut probe, &err) => {
                tracing::debug!(
                    error = %err,
                    "warm TDS client was stale pre-execution; retrying on a fresh connection"
                );
                drop(warm);
                drop(probe);
                return execute_tds_on_fresh_client(
                    profile,
                    sql,
                    events,
                    rows_tx,
                    pool,
                    key,
                    session,
                    cancel_slot,
                    "fresh TDS connection opened (stale-warm retry)",
                )
                .await;
            }
            Err(err) => return Err(err),
        }
    }

    execute_tds_on_fresh_client(
        profile,
        sql,
        events,
        rows_tx,
        pool,
        key,
        session,
        cancel_slot,
        "fresh TDS connection opened",
    )
    .await
}

/// Stores the PostgreSQL wire-cancel hook into the shared cancel slot. The
/// cancel request runs on its own short connection; fire and forget — cancel
/// is best-effort by protocol design.
pub fn register_pg_cancel(cancel_slot: &CancelSlot, client: &sqlly_engines::pg::PgClient) {
    let handle = sqlly_engines::pg::cancel_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
        tokio::spawn(async move {
            if let Err(error) = handle.cancel().await {
                tracing::debug!(%error, "postgres cancel request failed");
            }
        });
    }));
}

/// Whether a pooled PG/MySQL client that returned an error can safely be
/// checked back into its warm pool rather than dropped. Clean server SQL
/// errors (syntax, constraint, permission) and client-side policy refusals
/// leave the wire connection healthy; connection loss, closed sockets, a
/// database change (`USE`), or a user/timeout cancel must drop the client.
fn should_repool_on_error(
    err: &StudioError,
    is_closed: bool,
    left_profile_database: bool,
    cancel_fired: bool,
) -> bool {
    !cancel_fired
        && !is_closed
        && !left_profile_database
        && !sqlly_engines::driver::is_connection_lost(err)
}

fn register_pg_cancel_tracked(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::pg::PgClient,
) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    let fired_clone = fired.clone();
    let handle = sqlly_engines::pg::cancel_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
        fired_clone.store(true, Ordering::Relaxed);
        tokio::spawn(async move {
            if let Err(error) = handle.cancel().await {
                tracing::debug!(%error, "postgres cancel request failed");
            }
        });
    }));
    fired
}

async fn maybe_repool_pg_on_error(
    pg_pool: &PgPool,
    key: String,
    client: sqlly_engines::pg::PgClient,
    profile: &ConnectionProfile,
    err: &StudioError,
    cancel_fired: &AtomicBool,
) {
    if !should_repool_on_error(
        err,
        client.is_closed(),
        false,
        cancel_fired.load(Ordering::Relaxed),
    ) {
        return;
    }
    // When the connection policy wrapped the batch in `BEGIN; …; ROLLBACK;`,
    // a server error aborts the batch before the closing `ROLLBACK`, leaving
    // PostgreSQL in an aborted transaction (`25P02`). Clear it before check-in;
    // if cleanup fails, drop the connection.
    if matches!(err, StudioError::QueryExecution(_))
        && (profile.auto_wrap_rollback || profile.enforce_read_only)
        && (sqlly_engines::pg::execute_batch_on_client(&client, "ROLLBACK")
            .await
            .is_err()
            || client.is_closed())
    {
        return;
    }
    pg_pool.checkin(key, client);
}

/// PostgreSQL arm: warm-pool checkout with the same stale-warm retry
/// contract as TDS, fresh connection otherwise. Clean server errors re-pool
/// the healthy connection so follow-up queries skip reconnecting.
#[allow(clippy::too_many_arguments)]
async fn run_pg_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    pg_pool: &PgPool,
    session: Option<&str>,
    pinned: &manual_tx::PinnedSessions,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    if let Some(session) = session {
        let key = pinned_pool_key(session, profile);
        if let Some(client) = pinned.take(&key)? {
            return run_on_pinned_pg(
                profile,
                sql,
                events,
                rows_tx,
                &key,
                pinned,
                client,
                cancel_slot,
            )
            .await;
        }
    }
    let key = PgPool::pool_key(session, profile);
    if let Some(warm) = pg_pool.checkout(&key) {
        // Same stale-warm retry contract as TDS: only a connection lost
        // before the server answered is retried.
        let mut probe = events.subscribe();
        let cancel_fired = register_pg_cancel_tracked(cancel_slot, &warm);
        match sqlly_engines::pg::execute_on_client(&warm, profile, sql, events, Some(rows_tx)).await
        {
            Ok(()) => {
                pg_pool.checkin(key, warm);
                return Ok(None);
            }
            Err(err) if warm_failure_is_retryable(&mut probe, &err) => {
                tracing::debug!(
                    error = %err,
                    "warm PG client was stale pre-execution; retrying on a fresh connection"
                );
                drop(warm);
                drop(probe);
            }
            Err(err) => {
                maybe_repool_pg_on_error(pg_pool, key, warm, profile, &err, &cancel_fired).await;
                return Err(err);
            }
        }
    }
    let client = sqlly_engines::pg::open_client(profile).await?;
    let cancel_fired = register_pg_cancel_tracked(cancel_slot, &client);
    let result =
        sqlly_engines::pg::execute_on_client(&client, profile, sql, events, Some(rows_tx)).await;
    match result {
        Ok(()) => {
            pg_pool.checkin(key, client);
            Ok(None)
        }
        Err(err) => {
            maybe_repool_pg_on_error(pg_pool, key, client, profile, &err, &cancel_fired).await;
            Err(err)
        }
    }
}

/// Stores the MySQL `KILL QUERY <id>` hook into the shared cancel slot. The
/// kill runs from a short side connection and stops the in-flight statement
/// without killing the session; MySQL permits it for the same user's
/// connections. Registered while the client is idle (cancel_handle briefly
/// locks the connection to read its server-assigned id).
pub async fn register_mysql_cancel(
    client: &sqlly_engines::mysql::MySqlClient,
    profile: &ConnectionProfile,
    cancel_slot: &CancelSlot,
) {
    let _ = register_mysql_cancel_tracked(client, profile, cancel_slot).await;
}

async fn register_mysql_cancel_tracked(
    client: &sqlly_engines::mysql::MySqlClient,
    profile: &ConnectionProfile,
    cancel_slot: &CancelSlot,
) -> Arc<AtomicBool> {
    let fired = Arc::new(AtomicBool::new(false));
    match sqlly_engines::mysql::cancel_handle(client, profile).await {
        Ok(handle) => {
            let fired_clone = fired.clone();
            *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
                fired_clone.store(true, Ordering::Relaxed);
                tokio::spawn(async move {
                    if let Err(error) = handle.cancel().await {
                        tracing::debug!(%error, "mysql cancel request failed");
                    }
                });
            }));
        }
        Err(error) => tracing::debug!(%error, "mysql cancel handle unavailable"),
    }
    fired
}

fn maybe_repool_mysql_on_error(
    mysql_pool: &MySqlPool,
    key: String,
    client: sqlly_engines::mysql::MySqlClient,
    err: &StudioError,
    cancel_fired: &AtomicBool,
) {
    if should_repool_on_error(
        err,
        client.is_closed(),
        client.left_profile_database(),
        cancel_fired.load(Ordering::Relaxed),
    ) {
        mysql_pool.checkin(key, client);
    }
}

/// MySQL arm: warm-pool checkout with the same stale-warm retry contract as
/// TDS/PG, fresh connection otherwise. Clean server errors re-pool the healthy
/// connection unless the session closed, was cancelled, or left the profile's
/// database.
#[allow(clippy::too_many_arguments)]
async fn run_mysql_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    mysql_pool: &MySqlPool,
    session: Option<&str>,
    pinned: &manual_tx::PinnedSessions,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    if let Some(session) = session {
        let key = pinned_pool_key(session, profile);
        if let Some(client) = pinned.take(&key)? {
            return run_on_pinned_mysql(
                profile,
                sql,
                events,
                rows_tx,
                &key,
                pinned,
                client,
                cancel_slot,
            )
            .await;
        }
    }
    let key = MySqlPool::pool_key(session, profile);
    if let Some(warm) = mysql_pool.checkout(&key) {
        // Same stale-warm retry contract as TDS/PG: only a connection lost
        // before the server answered is retried.
        let mut probe = events.subscribe();
        let cancel_fired = register_mysql_cancel_tracked(&warm, profile, cancel_slot).await;
        match sqlly_engines::mysql::execute_on_client(&warm, profile, sql, events, Some(rows_tx))
            .await
        {
            Ok(outcome) => {
                // A `USE` moved the live database off the pool key (or it
                // could not be confirmed) — discard rather than re-pool.
                if !outcome.should_discard_client() {
                    mysql_pool.checkin(key, warm);
                }
                return Ok(None);
            }
            Err(err) if warm_failure_is_retryable(&mut probe, &err) => {
                tracing::debug!(
                    error = %err,
                    "warm MySQL client was stale pre-execution; retrying on a fresh connection"
                );
                drop(warm);
                drop(probe);
            }
            Err(err) => {
                maybe_repool_mysql_on_error(mysql_pool, key, warm, &err, &cancel_fired);
                return Err(err);
            }
        }
    }
    let client = sqlly_engines::mysql::open_client(profile).await?;
    let cancel_fired = register_mysql_cancel_tracked(&client, profile, cancel_slot).await;
    let result =
        sqlly_engines::mysql::execute_on_client(&client, profile, sql, events, Some(rows_tx)).await;
    match result {
        Ok(outcome) => {
            if !outcome.should_discard_client() {
                mysql_pool.checkin(key, client);
            }
            Ok(None)
        }
        Err(err) => {
            maybe_repool_mysql_on_error(mysql_pool, key, client, &err, &cancel_fired);
            Err(err)
        }
    }
}

/// SQLite arm: in-process, no pool — the cancel hook is the connection's
/// `interrupt` handle.
/// SQLite arm: register the connection interrupt handle for Cancel.
pub fn register_sqlite_cancel(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::sqlite::SqliteClient,
) {
    let interrupt = sqlly_engines::sqlite::interrupt_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") =
        Some(Box::new(move || interrupt.interrupt()));
}

async fn run_sqlite_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::sqlite::open_client(profile).await?;
    register_sqlite_cancel(cancel_slot, &client);
    sqlly_engines::sqlite::execute_on_client(&client, profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

/// DuckDB arm: in-process like SQLite (one shared database instance per file
/// inside the driver, no pool here); Cancel is the connection's `interrupt`.
pub fn register_duckdb_cancel(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::duckdb::DuckDbClient,
) {
    let interrupt = sqlly_engines::duckdb::interrupt_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") =
        Some(Box::new(move || interrupt.interrupt()));
}

async fn run_duckdb_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::duckdb::open_client(profile).await?;
    register_duckdb_cancel(cancel_slot, &client);
    sqlly_engines::duckdb::execute_on_client(&client, profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

pub fn register_lance_cancel(cancel_slot: &CancelSlot, client: &sqlly_engines::lance::LanceClient) {
    let handle = sqlly_engines::lance::cancel_handle(client);
    *cancel_slot.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(Box::new(move || handle.cancel()));
}

async fn run_lance_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::lance::open_client(profile).await?;
    register_lance_cancel(cancel_slot, &client);
    sqlly_engines::lance::execute_on_client(&client, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

/// ClickHouse arm: one HTTP session per query, no pool. Cancel releases
/// the driver's response loop at once and sends `KILL QUERY` for the
/// statement's `query_id` from a second request.
pub fn register_clickhouse_cancel(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::clickhouse::ClickHouseClient,
) {
    let handle = sqlly_engines::clickhouse::cancel_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
        let kill = handle.cancel();
        tokio::spawn(async move {
            if let Err(error) = kill.await {
                tracing::debug!(%error, "clickhouse cancel request failed");
            }
        });
    }));
}

async fn run_clickhouse_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::clickhouse::open_client(profile).await?;
    register_clickhouse_cancel(cancel_slot, &client);
    sqlly_engines::clickhouse::execute_on_client(&client, profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

/// Azure Data Explorer arm: one HTTP request per run, no pool. Cancel
/// releases the response at once and sends `.cancel query` for the request
/// id; the outcome (confirmed by the cluster, or only stopped locally) is
/// published to the run's Messages. The spawned task holds a bus sender
/// until the cancel request settles, so the message lands before the drain
/// reports the cancellation.
pub fn register_kusto_cancel(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::kusto::KustoClient,
    events: &EventBus,
) {
    let handle = sqlly_engines::kusto::cancel_handle(client);
    let events = events.clone();
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || {
        let session = handle.running_session();
        let cancel = handle.cancel();
        tokio::spawn(async move {
            let outcome = cancel.await;
            tracing::debug!(?outcome, "kusto cancel request settled");
            sqlly_engines::kusto::publish_cancel_outcome(&events, session, &outcome);
        });
    }));
}

/// Drops an unused cancel hook with its run, including when the run's future
/// is dropped by an abort. Such a hook holds a bus sender, and the drain only
/// ends once every sender is gone.
pub(super) struct ReleaseHook<'a>(pub(super) &'a CancelSlot);

impl Drop for ReleaseHook<'_> {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.0.lock() {
            slot.take();
        }
    }
}

async fn run_kusto_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::kusto::open_client(profile).await?;
    register_kusto_cancel(cancel_slot, &client, events);
    let _release = ReleaseHook(cancel_slot);
    sqlly_engines::kusto::execute_on_client(&client, profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

/// Oracle arm: one session per query (no pool yet); Cancel is the session's
/// `break_execution`, which fails the running statement with ORA-01013.
pub fn register_oracle_cancel(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::oracle::OracleClient,
) {
    let handle = sqlly_engines::oracle::break_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") =
        Some(Box::new(move || handle.break_execution()));
}

async fn run_oracle_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
    exact_values: bool,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::oracle::open_client(profile).await?;
    register_oracle_cancel(cancel_slot, &client);
    let rows_tx = Some(rows_tx);
    if exact_values {
        sqlly_engines::oracle::execute_exact_on_client(&client, profile, sql, events, rows_tx).await
    } else {
        sqlly_engines::oracle::execute_on_client(&client, profile, sql, events, rows_tx).await
    }
    .map(|()| None)
}

/// libSQL / Turso arm: one Hrana request per script, no pool. Cancel
/// releases the driver's in-flight request; the server has no kill
/// primitive, so the statement finishes there on its own.
pub fn register_libsql_cancel(
    cancel_slot: &CancelSlot,
    client: &sqlly_engines::libsql::LibSqlClient,
) {
    let handle = sqlly_engines::libsql::cancel_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || handle.cancel()));
}

async fn run_libsql_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::libsql::open_client(profile).await?;
    register_libsql_cancel(cancel_slot, &client);
    sqlly_engines::libsql::execute_on_client(&client, profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

/// Redis arm: one connection per script, no pool. Cancel releases the
/// driver's command loop at once; dropping the client closes the socket.
pub fn register_redis_cancel(cancel_slot: &CancelSlot, client: &sqlly_engines::redis::RedisClient) {
    let handle = sqlly_engines::redis::cancel_handle(client);
    *cancel_slot.lock().expect("cancel slot poisoned") = Some(Box::new(move || handle.cancel()));
}

async fn run_redis_query(
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: &sqlly_core::RowSender,
    cancel_slot: &CancelSlot,
) -> StudioResult<Option<String>> {
    let client = sqlly_engines::redis::open_client(profile).await?;
    register_redis_cancel(cancel_slot, &client);
    sqlly_engines::redis::execute_on_client(&client, profile, sql, events, Some(rows_tx))
        .await
        .map(|()| None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: std::time::Duration = std::time::Duration::from_millis(20);

    #[tokio::test]
    async fn a_warm_probe_that_never_answers_gives_up() {
        let started = std::time::Instant::now();
        let result =
            within_warm_probe_timeout(LIMIT, std::future::pending::<StudioResult<()>>()).await;
        assert!(matches!(
            result,
            Err(sqlly_core::StudioError::ConnectionMessage(ref message))
                if message.key() == Some("services.query.errors.pooled_connection_timeout")
        ));
        assert!(started.elapsed() >= LIMIT);
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_warm_probe_that_answers_keeps_its_result() {
        let result =
            within_warm_probe_timeout(LIMIT, async { Ok::<_, sqlly_core::StudioError>(42) }).await;
        assert_eq!(result.unwrap(), 42);
    }

    fn lost() -> StudioError {
        sqlly_engines::driver::connection_lost("connection reset by peer")
    }

    // https://github.com/dbeaver/dbeaver/issues/42013
    #[test]
    fn a_server_rejected_statement_is_never_retried() {
        let bus = EventBus::new(8);
        let mut untouched = bus.subscribe();
        assert!(
            warm_failure_is_retryable(&mut untouched, &lost()),
            "the connection was gone before the server answered: the retry is safe"
        );
        let mut rejected = bus.subscribe();
        bus.publish(sqlly_core::EventPayload::Error {
            error: "current transaction is aborted (SQLSTATE 25P02)".into(),
        })
        .unwrap();
        assert!(
            !warm_failure_is_retryable(&mut rejected, &lost()),
            "the server saw the statement: it must not be sent twice"
        );
    }

    // A server error on a batch's first statement arrives before any event
    // (MySQL answers `query_iter` with it). Retrying it on a fresh connection
    // reran work that reached the server, without the lane's `SET ROLE`, so a
    // denied statement could come back as success.
    #[test]
    fn a_silent_server_error_is_never_retried() {
        let bus = EventBus::new(8);
        for error in [
            StudioError::QueryExecution(
                "Server error: `ERROR 42000 (1142): INSERT command denied'".into(),
            ),
            StudioError::QueryExecution("Server error: `ERROR 40001 (1213): Deadlock'".into()),
            StudioError::PermissionDenied("SELECT-only connection".into()),
            StudioError::InvalidInput("Empty query".into()),
        ] {
            let mut silent = bus.subscribe();
            assert!(
                !warm_failure_is_retryable(&mut silent, &error),
                "{error} reached the server or is not a dead connection"
            );
        }
    }

    #[test]
    fn the_warm_probe_limit_is_short() {
        assert!(WARM_PROBE_TIMEOUT <= std::time::Duration::from_secs(5));
    }

    // https://github.com/Sequel-Ace/Sequel-Ace/issues/2318
    #[test]
    fn a_dead_warm_client_is_retried_only_when_nothing_reached_the_server() {
        let bus = EventBus::new(8);
        let mut silent = bus.subscribe();
        assert!(warm_failure_is_retryable(&mut silent, &lost()));

        let mut after_output = bus.subscribe();
        bus.publish(sqlly_core::EventPayload::ConnectionOpened {
            connection_id: sqlly_core::ConnectionId::new(),
        })
        .unwrap();
        assert!(!warm_failure_is_retryable(&mut after_output, &lost()));
    }

    #[test]
    fn clean_server_errors_repool_while_broken_cancelled_or_moved_sessions_drop() {
        let syntax = StudioError::QueryExecution("syntax error at or near \"FROM\"".into());
        let refused = StudioError::PermissionDenied("SELECT-only connection".into());
        assert!(should_repool_on_error(&syntax, false, false, false));
        assert!(should_repool_on_error(&refused, false, false, false));
        // Broken connection, closed client, `USE` off profile DB, or cancel all drop.
        assert!(!should_repool_on_error(&lost(), false, false, false));
        assert!(!should_repool_on_error(&syntax, true, false, false));
        assert!(!should_repool_on_error(&syntax, false, true, false));
        assert!(!should_repool_on_error(&syntax, false, false, true));
    }
}

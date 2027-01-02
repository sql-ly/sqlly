//! Streaming query execution port — the direct-wire path the GPUI results grid
//! and LSP adapter both consume.
//!
//! The default impl drives `sqlly_engines::tds::execute_on_client` exactly like the CLI
//! engine does, but instead of framing `EngineFrame`s over stdout it maps the
//! `EventBus` lifecycle events + bounded `RowChannel` batches onto the native
//! [`QueryEvent`] enum on an `mpsc` channel. No serialization is involved on
//! this path.
//!
//! Module layout: [`spill`] owns the spill-to-disk machinery (manifest types,
//! thresholds, tracker), [`producer`] owns driver dispatch + server-side
//! cancel; this module orchestrates them (executor, drain loop) and re-exports
//! the public surface so `crate::query::X` paths are stable.

#[cfg(not(target_arch = "wasm32"))]
pub mod docstore;
mod large_cells;
#[cfg(not(target_arch = "wasm32"))]
mod manual_tx;
pub mod multi_target;
#[cfg(not(target_arch = "wasm32"))]
mod producer;
mod run_failure;
#[cfg(not(target_arch = "wasm32"))]
mod script_session;
mod spill;
// Used by the browser build; compiled natively for its tests.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod spill_stage;
#[cfg(not(target_arch = "wasm32"))]
mod unstopped;
#[cfg(not(target_arch = "wasm32"))]
mod warehouse;

/// Lane prefix for isolated one-shot sessions (such as Security Simulator
/// impersonation or role-switched probes) that must always open a fresh
/// physical connection and drop it on completion, error, timeout, or cancel.
pub const EPHEMERAL_LANE_PREFIX: &str = "ephemeral:";

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use manual_tx::commit_failed;
#[cfg(not(target_arch = "wasm32"))]
pub use manual_tx::{ManualTxNotes, ManualTxState, TransactionEnded, transaction_session};

/// How a tab's transaction is to end. The browser build's tabs name it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionEnd {
    Commit,
    Rollback,
}

pub use large_cells::{CellLimits, TruncatedCell, TruncatedKind, truncate_rows};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use producer::disarm;
#[cfg(not(target_arch = "wasm32"))]
pub use producer::{
    CancelHook, CancelSlot, register_duckdb_cancel, register_libsql_cancel, register_mysql_cancel,
    register_oracle_cancel, register_pg_cancel, register_sqlite_cancel, register_tds_cancel,
    run_query_producer,
};
pub use run_failure::RunFailure;
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) use spill::estimate_row_bytes;
pub use spill::{
    RESULT_MEMORY_BUDGET_BYTES, SPILL_ROW_THRESHOLD, SpillManifestData, SpillResultSetData,
    result_memory_budget_bytes, set_result_memory_budget_bytes, set_spill_row_threshold,
    spill_row_threshold, take_spilled_rows,
};
#[cfg(not(target_arch = "wasm32"))]
pub use unstopped::{Cancelled, Unstopped, cancels_answered, unstopped_statements};

#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn, StudioError, StudioResult};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_core::{EventBus, EventPayload, EventSubscription, RowReceiver, row_channel};
use tokio::sync::mpsc;
#[cfg(not(target_arch = "wasm32"))]
use tokio::task::JoinHandle;

#[cfg(not(target_arch = "wasm32"))]
use spill::SpillTracker;

/// Why rows that ended without [`QueryEvent::Completed`] are not the whole
/// answer. A producer that dies ends its stream with `Cancelled`.
pub const STOPPED_EARLY: &str = "the source stopped before it had sent every row";

/// Native, zero-copy-ish streaming contract for query results. This is the
/// canonical event type both the GPUI results grid and the LSP adapter consume;
/// no `serde` is involved on the GPUI path.
#[derive(Debug, Clone)]
pub enum QueryEvent {
    /// Emitted once when the server starts processing the query.
    Started,
    /// Metadata for a result set; precedes any [`QueryEvent::Rows`] for this index.
    ResultSet {
        index: usize,
        columns: Vec<ResultColumn>,
    },
    /// A batch of rows for a result set. `index` matches the preceding `ResultSet`.
    Rows {
        index: usize,
        rows: Vec<Vec<CellValue>>,
    },
    /// Cells in the preceding [`QueryEvent::Rows`] batches that were cut to a
    /// preview at fetch time. Additive: consumers that ignore it just see
    /// shorter strings. Never crosses the engine wire (no frame tag).
    TruncatedCells {
        index: usize,
        cells: Vec<large_cells::TruncatedCell>,
    },
    /// Rows-affected count for the preceding result set.
    RowCount { index: usize, rows_affected: u64 },
    /// Count-only live progress for a result set whose row payloads are no
    /// longer being forwarded (row threshold or byte budget reached).
    /// `rows_seen` is the running total of rows observed by the executor so
    /// far — distinct from [`QueryEvent::RowCount`], which carries the
    /// server-reported rows-affected count. Fallback for suppressed sets
    /// whose spill file could not be flushed — the common suppressed path
    /// emits [`QueryEvent::SpillWindow`] instead, which carries the count.
    RowsProgress { index: usize, rows_seen: usize },
    /// Live paging window over a suppressed result set's GROWING spill file:
    /// rows `0..rows_available` are durably flushed to `spill_file` and safe
    /// to page mid-query. Emitted only for suppressed sets, at the progress
    /// cadence, strictly after a successful flush; `rows_available` is
    /// monotonic per set. The path is a BORROW — the executor still owns the
    /// file, and the final [`QueryEvent::SpillManifest`] (authoritative; it
    /// supersedes every `SpillWindow`) transfers deletion ownership to the
    /// consumer as usual. A consumer must never read at/after
    /// `rows_available`: the on-disk index can run ahead of the flushed data
    /// between ticks.
    SpillWindow {
        index: usize,
        spill_file: String,
        rows_available: usize,
    },
    /// Non-fatal info message from the server.
    Message { text: String },
    /// The connection's current database changed (a `USE` took effect).
    /// Carries the new database name so the UI can retarget the tab's session.
    DatabaseChanged { name: String },
    /// Server-reported execution statistics for the request (Azure Data
    /// Explorer's `QueryResourceConsumption`, normalized). Unreported
    /// fields are `None`, never zero. Additive: consumers that ignore it
    /// lose nothing else.
    ServerStatistics {
        statistics: Box<sqlly_core::ServerStatistics>,
    },
    /// The query asked for result set `index` to be drawn as a chart
    /// (Kusto's `render`). Additive like [`QueryEvent::ServerStatistics`].
    Visualization {
        index: usize,
        visualization: sqlly_core::ResultVisualization,
    },
    /// Fatal error — the stream ends after this.
    Error { message: String },
    /// Normal completion. Always the terminal event for a successful query.
    Completed { elapsed_ms: u128 },
    /// The query was cancelled via [`QueryExecutor::cancel`]. Terminal.
    Cancelled,
    /// Spill manifest emitted when a result set exceeds the in-memory
    /// threshold and rows are written to disk files instead of (or in
    /// addition to) being streamed via [`QueryEvent::Rows`]. The GPUI app
    /// loads rows on demand from the spill files via `SpillRowPager`.
    SpillManifest { manifest: SpillManifestData },
}

/// How a run hands over its values.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Values {
    /// Large cells cut to a preview, many rows kept in a file: for a grid.
    Previews,
    /// Every row forwarded, every cell whole.
    Full,
    /// The same, and a value that cannot be read is an error.
    Exact,
}

/// The trait default for executors without manual-commit support.
#[cfg(not(target_arch = "wasm32"))]
fn manual_commit_unavailable() -> StudioError {
    StudioError::CapabilityNotSupportedMessage(sqlly_core::DisplayMessage::new(
        "services.query.errors.manual_commit_unavailable",
        "Manual commit mode is not available for this query service",
    ))
}

/// The transaction on a script's pinned connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptTransactionState {
    Open,
    /// Still open, but an error in it means it can only be rolled back.
    Aborted,
    /// Something in the script committed it or rolled it back.
    Ended,
    /// A transaction is open, but the server has no way to say whether it is
    /// still the one the run began (SQL Server 2014 and older).
    Untraceable,
}

/// Handle returned by [`QueryExecutor::execute`]. The caller drains `events`
/// for the result stream and uses `task_id` to cancel the query.
pub struct QueryHandle {
    pub task_id: String,
    pub events: mpsc::Receiver<QueryEvent>,
}

/// Whether this [`QueryEvent::Message`] says that the run's changes were, or
/// may have been, rolled back at its end. Always `false` in the browser.
pub fn says_changes_not_kept(message: &str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    let not_kept = sqlly_engines::tds::says_changes_not_kept(message);
    #[cfg(target_arch = "wasm32")]
    let not_kept = {
        let _ = message;
        false
    };
    not_kept
}

/// `queries` for a caller that puts what it sends on the audit trail itself,
/// before it sends it, and sends nothing it could not record. Without this its
/// changes would be there twice.
pub fn recorded_by_caller(
    queries: &std::sync::Arc<dyn QueryExecutor>,
) -> std::sync::Arc<dyn QueryExecutor> {
    queries
        .recorded_by_caller()
        .unwrap_or_else(|| std::sync::Arc::clone(queries))
}

/// Port: streaming query execution with cancellation.
///
/// `execute` opens a bounded channel the caller drains while the engine pulls
/// rows from the server; `cancel` aborts a running task by id. The default impl
/// is wired to `sqlly_engines::tds::execute_on_client` + `EventBus` + `RowChannel`,
/// mirroring the CLI engine path but emitting native [`QueryEvent`]s.
#[async_trait]
pub trait QueryExecutor: Send + Sync {
    /// The executor below, when this one puts changes on the audit trail
    /// before it sends them. See [`recorded_by_caller`].
    fn recorded_by_caller(&self) -> Option<std::sync::Arc<dyn QueryExecutor>> {
        None
    }

    /// What is known about a run whose stream has ended with an error. `None`
    /// where only the text arrives, as from another machine.
    fn run_failure(&self, _task_id: &str) -> Option<RunFailure> {
        None
    }

    /// Whether the connection of this tab still has a transaction open that
    /// was begun in a run, once its stream has ended. `false` where that is
    /// not known.
    fn leaves_transaction_open(&self, _profile: &ConnectionProfile, _session: &str) -> bool {
        false
    }

    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle>;

    /// Execute in a named warm-connection lane (e.g. a query tab's id). Two
    /// executions with the same session key share a warm client; distinct
    /// keys never do. `None` uses the shared default lane. The default body
    /// ignores the session (ports without pooling — browser, test fakes).
    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let _ = session;
        self.execute(profile, sql, row_buffer).await
    }

    /// Like [`Self::execute_in_session`], but oversized cells arrive whole:
    /// no 8 KiB preview cut and no [`QueryEvent::TruncatedCells`]. For
    /// consumers that write every value out — exports, dumps, transfers, the
    /// CLI — rather than paint a grid. Every row is forwarded as
    /// [`QueryEvent::Rows`] (nothing is withheld into a spill file), so the
    /// consumer must write rows as they arrive: memory stays bounded by the
    /// bounded event channel, whose backpressure stops the drain pulling
    /// rows until the consumer catches up.
    ///
    /// The default body falls back to [`Self::execute_in_session`]: a port
    /// that cannot deliver full values still cuts previews and may still
    /// withhold rows into a spill file, so callers must keep handling
    /// `TruncatedCells` and `SpillManifest`.
    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_in_session(profile, session, sql, row_buffer)
            .await
    }

    /// Like [`Self::execute_full_values`], for a reader that compares what it
    /// gets: a value the client could not read ends the query with an error
    /// instead of arriving as a text that says so, which would equal the same
    /// text from another server.
    ///
    /// The default body falls back to [`Self::execute_full_values`].
    async fn execute_exact_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_full_values(profile, session, sql, row_buffer)
            .await
    }

    /// A results-grid run: [`Self::execute_in_session`] for a consumer that
    /// pages a large result from its spill file (the results view) rather
    /// than collecting every row. The browser build overrides it to keep
    /// rows past the spill threshold in browser storage; everywhere else it
    /// is `execute_in_session`, which already spills.
    async fn execute_for_grid(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_in_session(profile, session, sql, row_buffer)
            .await
    }

    /// Drop every warm connection held for this profile (any lane). Hosts
    /// call this when the profile is edited, disconnected, or its Entra
    /// account changes, so stale-credential sessions never linger until the
    /// idle TTL. Default no-op for ports without pooling.
    fn evict_profile(&self, profile: &ConnectionProfile) {
        let _ = profile;
    }

    /// Like [`Self::evict_profile`], but open transactions stay.
    fn evict_idle_connections(&self, profile: &ConnectionProfile) {
        let _ = profile;
    }

    /// Close the warm connections of every session whose name starts with
    /// `prefix`, and those still busy as soon as their statement ends. For a
    /// job that named its sessions after itself and is over; the prefix must
    /// not be used again. Default no-op for ports without pooling.
    fn close_sessions(&self, prefix: &str) {
        let _ = prefix;
    }

    /// The name for a session that [`Self::close_sessions`] is going to end.
    /// A port whose connections are opened elsewhere cannot close them from
    /// here; it answers with a name that gives every statement a connection of
    /// its own.
    fn closable_session(&self, name: &str) -> String {
        name.to_string()
    }

    /// Open a manual transaction on a dedicated client for `session` (a tab id).
    /// Idempotent: a second call while one is open returns the current state.
    /// Manual commit mode is a desktop-only feature; the types live behind the
    /// same `not(wasm32)` gate as the `manual_tx` module, so gate the method too.
    #[cfg(not(target_arch = "wasm32"))]
    async fn begin_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> StudioResult<ManualTxState> {
        let _ = (profile, session);
        Err(manual_commit_unavailable())
    }

    /// COMMIT or ROLLBACK the pinned transaction and release the client back to
    /// the tab's warm lane (clean) or drop it (any error).
    #[cfg(not(target_arch = "wasm32"))]
    async fn end_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        end: TransactionEnd,
    ) -> StudioResult<TransactionEnded> {
        let _ = (profile, session, end);
        Err(manual_commit_unavailable())
    }

    /// Lets go of the transaction without waiting for a statement that still
    /// runs in it: the server rolls back when its connection closes.
    #[cfg(not(target_arch = "wasm32"))]
    fn abandon_manual_transaction(&self, profile: &ConnectionProfile, session: &str) {
        let _ = (profile, session);
    }

    /// Current pinned-session state for `session`, if any. Pure lookup.
    #[cfg(not(target_arch = "wasm32"))]
    fn manual_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> Option<ManualTxState> {
        let _ = (profile, session);
        None
    }

    /// More about the transaction of `session` than its state. Pure lookup.
    #[cfg(not(target_arch = "wasm32"))]
    fn manual_transaction_notes(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> ManualTxNotes {
        let _ = (profile, session);
        ManualTxNotes::default()
    }

    /// Pins one connection for a script run under `session`, so batches share
    /// its transactions, temporary tables and `USE` (as in `sqlcmd`); with
    /// `begin`, inside one transaction. `false` when this executor cannot
    /// pin for the profile's engine: batches then run on pooled connections.
    async fn open_script_session(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        begin: bool,
    ) -> StudioResult<bool> {
        let _ = (profile, session, begin);
        Ok(false)
    }

    /// Whether the pinned script session's connection was lost (the server
    /// then rolled back what it had open).
    fn script_session_lost(&self, profile: &ConnectionProfile, session: &str) -> bool {
        let _ = (profile, session);
        false
    }

    /// Whether SQLly itself closed the lost session: the time limit ran out
    /// just as a statement ended, and the cancel could have hit the next.
    fn script_session_let_go(&self, profile: &ConnectionProfile, session: &str) -> bool {
        let _ = (profile, session);
        false
    }

    /// What became of the transaction on a pinned script session. `ending`
    /// asks for the last check before the commit, which may drop the script's
    /// own savepoints. `None` when this executor cannot tell.
    async fn script_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        ending: bool,
    ) -> StudioResult<Option<ScriptTransactionState>> {
        let _ = (profile, session, ending);
        Ok(None)
    }

    /// Ends a pinned script session: commits (`Some(true)`) or rolls back
    /// (`Some(false)`) the transaction `open_script_session` began, then rolls
    /// back anything the script itself left open. `Ok(true)` when it did.
    /// [`StudioError::Connection`] means the connection broke during the
    /// commit or rollback, so its outcome is not known; after any other
    /// error nothing was committed.
    async fn close_script_session(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        commit: Option<bool>,
    ) -> StudioResult<bool> {
        let _ = (profile, session, commit);
        Ok(false)
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()>;
}

#[cfg(not(target_arch = "wasm32"))]
struct RunningQuery {
    producer: JoinHandle<()>,
    cancel: CancelSlot,
    /// Key of the kept session this may run on.
    pinned_key: Option<String>,
    /// Ends the events of a run that is left to end by itself.
    stop_events: Arc<tokio::sync::Notify>,
}

/// How long a cancelled statement gets to end by itself when its session is
/// kept for a transaction.
#[cfg(not(target_arch = "wasm32"))]
const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a tab waits for the answer to a ROLLBACK.
#[cfg(not(target_arch = "wasm32"))]
const ROLLBACK_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// Real query executor backed by `sqlly-tds`.
///
/// Owns a task table of in-flight query producers so [`cancel`] can abort
/// them. The drain task is detached — it ends naturally when both the
/// `EventBus` subscription and the `RowChannel` close (producer dropped or
/// aborted, or the caller dropped the receiver).
///
/// TDS queries run on warm pooled clients (`tds_pool`): checkout removes the
/// lane's idle client (concurrent queries on the same lane open parallel
/// fresh connections — no head-of-line blocking), a clean completion checks
/// the client back in, and any error/cancellation drops it. This is the
/// primary latency win for Microsoft Entra profiles: every fresh Entra
/// connection pays AAD token validation at the Azure SQL gateway, which
/// dominates small-query latency. A read whose warm client turns out to be
/// dead before any event was published is retried once on a fresh connection.
/// On SQL Server and MySQL anything else is sent only after the warm client
/// has shown that it is alive, and never a second time, because the server may
/// have run it; PostgreSQL repeats only what was never sent.
///
/// [`cancel`]: QueryExecutor::cancel
#[cfg(not(target_arch = "wasm32"))]
pub struct DefaultQueryExecutor {
    tasks: Arc<Mutex<HashMap<String, RunningQuery>>>,
    pool: crate::tds_pool::TdsPool,
    pg_pool: crate::tds_pool::PgPool,
    mysql_pool: crate::tds_pool::MySqlPool,
    pinned: manual_tx::PinnedSessions,
    failures: run_failure::RunFailures,
}

#[cfg(not(target_arch = "wasm32"))]
impl DefaultQueryExecutor {
    pub fn new() -> Self {
        Self::with_pool(crate::tds_pool::TdsPool::new())
    }

    /// Share one pool across services (query executor + row editing) so the
    /// reaper and profile eviction cover every warm client the app holds.
    pub fn with_pool(pool: crate::tds_pool::TdsPool) -> Self {
        crate::vault::install();
        docstore::install_reader();
        pool.spawn_reaper();
        let pg_pool = crate::tds_pool::PgPool::new();
        pg_pool.spawn_reaper();
        let mysql_pool = crate::tds_pool::MySqlPool::new();
        mysql_pool.spawn_reaper();
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            pool,
            pg_pool,
            mysql_pool,
            pinned: manual_tx::PinnedSessions::default(),
            failures: Default::default(),
        }
    }

    /// The shared warm-client pool (row editing uses a dedicated lane on it).
    pub fn pool(&self) -> &crate::tds_pool::TdsPool {
        &self.pool
    }

    async fn checkout_manual_client(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        kind: sqlly_core::ConnectionKind,
    ) -> StudioResult<manual_tx::PinnedClient> {
        use sqlly_core::ConnectionKind;
        match kind {
            ConnectionKind::Tds => {
                let key = crate::tds_pool::TdsPool::pool_key(Some(session), profile);
                if let Some(client) = self.pool.checkout(&key) {
                    return Ok(manual_tx::PinnedClient::Tds(client));
                }
                sqlly_engines::tds::open_client(profile)
                    .await
                    .map(manual_tx::PinnedClient::Tds)
            }
            ConnectionKind::PostgresWire => {
                let key = crate::tds_pool::PgPool::pool_key(Some(session), profile);
                let begun = producer::BegunByHand::before_run(
                    &self.pg_pool,
                    Some(session),
                    &key,
                    profile,
                    "",
                )?;
                if let Some(client) = self.pg_pool.checkout(&key).filter(|c| !c.is_closed()) {
                    // From here on the transaction is the manual one.
                    begun.note(None);
                    return Ok(manual_tx::PinnedClient::Pg(client));
                }
                begun.check_new_connection()?;
                sqlly_engines::pg::open_client(profile)
                    .await
                    .map(manual_tx::PinnedClient::Pg)
            }
            ConnectionKind::MySqlWire => {
                let key = crate::tds_pool::MySqlPool::pool_key(Some(session), profile);
                let begun = producer::BegunByHand::before_run(
                    &self.mysql_pool,
                    Some(session),
                    &key,
                    profile,
                    "",
                )?;
                if let Some(client) =
                    producer::checkout_live_mysql_client(&self.mysql_pool, &key, false).await
                {
                    // The check before was a question for the status too.
                    let status = sqlly_engines::mysql::session_status(&client).await;
                    if begun.is_known() && status.is_none_or(|status| status.in_transaction) {
                        // `START TRANSACTION` would commit it.
                        self.mysql_pool.checkin(key, client);
                        return Err(manual_tx::transaction_already_open());
                    }
                    begun.note(None);
                    return Ok(manual_tx::PinnedClient::MySql(client));
                }
                begun.check_new_connection()?;
                sqlly_engines::mysql::open_client(profile)
                    .await
                    .map(manual_tx::PinnedClient::MySql)
            }
            other => Err(StudioError::CapabilityNotSupportedMessage(
                sqlly_core::DisplayMessage::new(
                    "services.query.errors.manual_commit_connection_kind_unsupported",
                    format!("Manual commit mode is not supported on {other:?} connections"),
                )
                .with_arg("connection_kind", format!("{other:?}")),
            )),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for DefaultQueryExecutor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DefaultQueryExecutor {
    /// Spawn the producer + drain for one execution.
    fn start_query(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
        values: Values,
    ) -> StudioResult<QueryHandle> {
        let task_id = uuid::Uuid::new_v4().to_string();
        let buffer = row_buffer.max(1);

        // QueryEvent channel the caller drains.
        let (event_tx, event_rx) = mpsc::channel::<QueryEvent>(buffer);

        // Lifecycle events flow on the broadcast EventBus; rows flow on the
        // bounded RowChannel for real backpressure. Both mirror the engine.
        let events = EventBus::new(1024);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(buffer);
        let producer_events = events.clone();
        drop(events); // only the producer + the subscription hold refs now

        let producer_profile = profile.clone();
        let producer_sql = sql.to_string();
        let producer_pool = self.pool.clone();
        let producer_pg_pool = self.pg_pool.clone();
        let producer_mysql_pool = self.mysql_pool.clone();
        let producer_session = session.map(str::to_string);
        let producer_pinned = self.pinned.clone();
        let cancel_slot: CancelSlot = Arc::new(Mutex::new(None));
        let producer_cancel_slot = cancel_slot.clone();

        // Producer: checks out (or opens) a client for the profile's engine
        // and streams the query to completion. On any error (including a
        // cancelled/aborted task) the client is dropped — its protocol stream
        // is in an unknown state and must not be reused. On clean completion
        // a TDS client is checked back into its lane for reuse. Rows +
        // lifecycle events are published as they arrive.
        let failures = self.failures.clone();
        let failed_id = task_id.clone();
        let producer = tokio::spawn(async move {
            let end = producer::run_query_producer_with_pinned(
                &producer_profile,
                &producer_sql,
                &producer_events,
                &rows_tx,
                &producer_pool,
                &producer_pg_pool,
                &producer_mysql_pool,
                producer_session.as_deref(),
                &producer_pinned,
                &producer_cancel_slot,
                values == Values::Exact,
            )
            .await;
            // Before the event, whose reader may ask at once. A driver that
            // ends well and reports an error passes on the server's.
            let failure = end.as_ref().err().map_or(RunFailure::Answered, |error| {
                RunFailure::of(error, producer_profile.database_type.connection_kind())
            });
            failures.note(&failed_id, failure);
            if let Err(error) = end {
                // A driver may return Err without publishing an
                // EventPayload::Error (e.g. when a SQL syntax error surfaces
                // before any events are emitted). Publish the error here so
                // the drain sees a terminal event instead of synthesizing
                // Cancelled.
                let _ = producer_events.publish(EventPayload::Error {
                    error: error.to_string(),
                });
            }
            // rows_tx + producer_events dropped here → the drain sees EOF on
            // both channels and emits the terminal event.
        });

        let stop_events = Arc::new(tokio::sync::Notify::new());

        // Track the producer so cancel() can stop it (server-side hook
        // first, then task abort).
        self.tasks.lock().expect("task table poisoned").insert(
            task_id.clone(),
            RunningQuery {
                producer,
                cancel: cancel_slot,
                pinned_key: session
                    .map(|session| crate::tds_pool::TdsPool::pinned_key(session, profile)),
                stop_events: stop_events.clone(),
            },
        );

        // Drain: maps EventBus + RowChannel → QueryEvent until both close,
        // then removes the producer from the task table. Detached — it ends
        // naturally on stream completion, cancellation, or receiver drop.
        let drain_tasks = self.tasks.clone();
        let drain_task_id = task_id.clone();
        tokio::spawn(async move {
            let spill = match values {
                Values::Full | Values::Exact => SpillTracker::streaming_full_values(),
                Values::Previews => {
                    SpillTracker::new(spill_row_threshold(), result_memory_budget_bytes())
                }
            };
            let last_word = event_tx.clone();
            tokio::select! {
                () = drain_query_stream_with(subscription, rows_rx, event_tx, spill) => {}
                () = stop_events.notified() => {
                    let _ = last_word.send(QueryEvent::Cancelled).await;
                }
            }
            drain_tasks
                .lock()
                .expect("task table poisoned")
                .remove(&drain_task_id);
        });

        Ok(QueryHandle {
            task_id,
            events: event_rx,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl QueryExecutor for DefaultQueryExecutor {
    fn run_failure(&self, task_id: &str) -> Option<RunFailure> {
        self.failures.of(task_id)
    }

    fn leaves_transaction_open(&self, profile: &ConnectionProfile, session: &str) -> bool {
        use crate::tds_pool::{MySqlPool, PgPool};
        use sqlly_core::ConnectionKind;
        let tab = producer::tab_of(session, profile);
        match profile.database_type.connection_kind() {
            ConnectionKind::PostgresWire => self
                .pg_pool
                .has_transaction(&tab, &PgPool::pool_key(Some(session), profile)),
            ConnectionKind::MySqlWire => self
                .mysql_pool
                .has_transaction(&tab, &MySqlPool::pool_key(Some(session), profile)),
            _ => false,
        }
    }

    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.execute_in_session(profile, None, sql, row_buffer)
            .await
    }

    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.start_query(profile, session, sql, row_buffer, Values::Previews)
    }

    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.start_query(profile, session, sql, row_buffer, Values::Full)
    }

    async fn execute_exact_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.start_query(profile, session, sql, row_buffer, Values::Exact)
    }

    fn close_sessions(&self, prefix: &str) {
        let closed = self.pool.close_lanes(prefix)
            + self.pg_pool.close_lanes(prefix)
            + self.mysql_pool.close_lanes(prefix);
        tracing::debug!(closed, "warm pool: closed the clients of a finished job");
    }

    fn evict_idle_connections(&self, profile: &ConnectionProfile) {
        let identity = profile.pool_identity();
        let evicted = self.pool.evict_identity(&identity)
            + self.pg_pool.evict_identity(&identity)
            + self.mysql_pool.evict_identity(&identity);
        if evicted > 0 {
            tracing::debug!(evicted, "warm pool: evicted clients for profile");
        }
    }

    fn evict_profile(&self, profile: &ConnectionProfile) {
        self.evict_idle_connections(profile);
        let kind = profile.database_type.connection_kind();
        let rollback_sql = manual_tx::end_sql(kind, TransactionEnd::Rollback);
        for mut client in self
            .pinned
            .drain_identity_clients(&crate::tds_pool::TdsPool::pinned_identity(profile))
        {
            tokio::spawn(async move {
                let _ = client.batch(rollback_sql).await;
            });
        }
    }

    async fn begin_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> StudioResult<ManualTxState> {
        use sqlly_core::ConnectionKind;
        let kind = profile.database_type.connection_kind();
        match kind {
            ConnectionKind::Tds | ConnectionKind::PostgresWire | ConnectionKind::MySqlWire => {}
            _ => {
                return Err(StudioError::CapabilityNotSupportedMessage(
                    sqlly_core::DisplayMessage::new(
                        "services.query.errors.manual_commit_engine_unsupported",
                        format!(
                            "Manual commit mode is not supported on {}",
                            profile.database_type.display_name()
                        ),
                    )
                    .with_arg("engine_name", profile.database_type.display_name()),
                ));
            }
        }
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        if let Some(state) = self.pinned.state(&key) {
            if state != ManualTxState::Lost {
                return Ok(state);
            }
            self.pinned.close(&key);
        }
        // Named before it is opened: that is the tunnel it goes through.
        let lane = manual_tx::home_lane(session);
        let home = crate::tds_pool::TdsPool::pool_key(Some(lane), profile);
        let mut client = self.checkout_manual_client(profile, lane, kind).await?;
        let restore = script_session::begin_manual(&mut client, profile).await?;
        self.pinned.open(key.clone(), client, home);
        if restore {
            self.pinned.restore_autocommit(&key);
        }
        Ok(self
            .pinned
            .state(&key)
            .unwrap_or(ManualTxState::Open { statements: 0 }))
    }

    async fn end_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        end: TransactionEnd,
    ) -> StudioResult<TransactionEnded> {
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        self.pinned.wait_until_idle(&key).await;
        let Some(mut held) = self.pinned.take(&key)? else {
            let nothing = self.pinned.nothing_to_commit(&key);
            let ended = if self.pinned.notes(&key).maybe_saved {
                TransactionEnded::Unknown
            } else {
                TransactionEnded::Whole
            };
            self.pinned.close(&key);
            return match end {
                TransactionEnd::Commit => Err(nothing),
                TransactionEnd::Rollback => Ok(ended),
            };
        };
        let nothing_open = held.nothing_open;
        let in_doubt = held.in_doubt;
        let ending = script_session::end_manual(held.client(), end, nothing_open, in_doubt);
        let (result, after) = if end == TransactionEnd::Rollback {
            // Closing the connection rolls back too. A COMMIT has no limit:
            // giving up on it would not tell what became of it.
            tokio::time::timeout(ROLLBACK_GRACE, ending)
                .await
                .unwrap_or((Ok(!nothing_open), script_session::After::Close))
        } else {
            ending.await
        };
        let result = result.map(|was_open| match (was_open, in_doubt) {
            (false, _) => TransactionEnded::NothingOpen,
            (true, true) => TransactionEnded::InDoubt,
            (true, false) => TransactionEnded::Whole,
        });
        if after == script_session::After::StillOpen {
            held.put_back();
            return result;
        }
        let restore_autocommit = self.pinned.restores_autocommit(&key);
        let home = self.pinned.home(&key);
        let mut client = held.close();
        let autocommit_is_back = if restore_autocommit {
            Some(
                after == script_session::After::Clean
                    && client.batch("SET autocommit = 1").await.is_ok(),
            )
        } else {
            None
        };
        let reuse = script_session::can_be_reused(after, profile.database_type, autocommit_is_back);
        if let (true, Some(home)) = (reuse, home) {
            match client {
                manual_tx::PinnedClient::Tds(c) => self.pool.checkin(home, c),
                manual_tx::PinnedClient::Pg(c) => self.pg_pool.checkin(home, c),
                manual_tx::PinnedClient::MySql(c) => self.mysql_pool.checkin(home, c),
                // The other engines have no manual transactions.
                _ => {}
            }
        }
        result
    }

    fn abandon_manual_transaction(&self, profile: &ConnectionProfile, session: &str) {
        self.pinned
            .close(&crate::tds_pool::TdsPool::pinned_key(session, profile));
    }

    fn manual_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> Option<ManualTxState> {
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        self.pinned.state(&key)
    }

    fn manual_transaction_notes(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> ManualTxNotes {
        self.pinned
            .notes(&crate::tds_pool::TdsPool::pinned_key(session, profile))
    }

    async fn open_script_session(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        begin: bool,
    ) -> StudioResult<bool> {
        use sqlly_core::ConnectionKind;
        crate::cloud_auth::warehouse::require_driver(profile.database_type)?;
        let kind = profile.database_type.connection_kind();
        let client = match kind {
            ConnectionKind::Tds | ConnectionKind::PostgresWire | ConnectionKind::MySqlWire => {
                Some(self.checkout_manual_client(profile, session, kind).await?)
            }
            _ => script_session::connect(profile, begin).await?,
        };
        let Some(mut client) = client else {
            return Ok(false);
        };
        let single = if begin {
            let id = script_session::begin(&mut client, profile.database_type).await?;
            Some(manual_tx::SingleTransaction { id })
        } else {
            None
        };
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        self.pinned.open_script(key, client, single);
        Ok(true)
    }

    async fn script_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        ending: bool,
    ) -> StudioResult<Option<ScriptTransactionState>> {
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        let Some(mut held) = self.pinned.take(&key)? else {
            return Err(StudioError::Connection(
                "the script's connection was lost".into(),
            ));
        };
        let single = self.pinned.single(&key);
        let state = script_session::transaction_state(held.client(), single.as_ref(), ending).await;
        if state.is_ok() {
            held.keep();
        }
        state.map(Some)
    }

    fn script_session_lost(&self, profile: &ConnectionProfile, session: &str) -> bool {
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        !matches!(self.pinned.state(&key), Some(ManualTxState::Open { .. }))
    }

    fn script_session_let_go(&self, profile: &ConnectionProfile, session: &str) -> bool {
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        self.pinned.was_let_go(&key)
    }

    async fn close_script_session(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        commit: Option<bool>,
    ) -> StudioResult<bool> {
        let key = crate::tds_pool::TdsPool::pinned_key(session, profile);
        let taken = self.pinned.take(&key);
        self.pinned.close(&key);
        let Ok(Some(mut held)) = taken else {
            // The connection is gone: the server rolled its transaction back.
            if commit == Some(true) {
                return Err(StudioError::QueryExecution(
                    "The connection was lost, so the script's transaction was rolled back instead of committed.".to_string(),
                ));
            }
            return Ok(false);
        };
        // Dropped afterwards, not pooled: a USE may have moved it off its
        // pool key.
        script_session::finish(held.client(), commit).await
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        if let Some(running) = self
            .tasks
            .lock()
            .expect("task table poisoned")
            .remove(task_id)
        {
            // Server-side first: stop the statement on the server, then
            // abort the local producer. Order matters — aborting first drops
            // the client, after which some backends have nothing to address
            // the cancel request at.
            let hook = running.cancel.lock().expect("cancel slot poisoned").take();
            if let Some(hook) = hook {
                hook();
            }
            let keeps_transaction = running
                .pinned_key
                .as_deref()
                .is_some_and(|key| self.pinned.rides_out_cancel(key));
            if !keeps_transaction {
                running.producer.abort();
                return Ok(());
            }
            running.stop_events.notify_one();
            let mut producer = running.producer;
            tokio::spawn(async move {
                if tokio::time::timeout(CANCEL_GRACE, &mut producer)
                    .await
                    .is_err()
                {
                    producer.abort();
                }
            });
        }
        Ok(())
    }
}

/// Drives the lifecycle-event subscription and the bounded row receiver until
/// both close, mapping every item onto a [`QueryEvent`] sent to `event_tx`.
/// When the streams end without a terminal event (`Completed` / `Error`) —
/// i.e. the producer was aborted — a synthetic [`QueryEvent::Cancelled`] is
/// emitted so the consumer always observes a terminal frame.
///
/// **Terminal events are always last.** Lifecycle events and row batches
/// travel on separate channels, so a fast query's `QueryCompleted` can reach
/// the drain while its row batches are still queued on the row channel.
/// Forwarding the terminal immediately would break the documented contract
/// ("`Completed` — always the terminal event") and make every
/// collect-until-Completed consumer (metadata service, value lookup,
/// showplan) silently lose the rows. The drain therefore *defers* the
/// terminal event (`Completed` / `Error` / `Cancelled`) until both channels
/// have closed and every buffered row batch has been forwarded.
///
/// If the consumer drops `event_rx`, `event_tx.send` returns `Err` and the
/// drain stops immediately; the producer then learns the consumer is gone via
/// `RowChannelClosed` on its next `send` and stops pulling from the server.
#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
async fn drain_query_stream(
    subscription: EventSubscription,
    rows_rx: RowReceiver,
    event_tx: mpsc::Sender<QueryEvent>,
) {
    drain_query_stream_with(
        subscription,
        rows_rx,
        event_tx,
        SpillTracker::new(spill_row_threshold(), result_memory_budget_bytes()),
    )
    .await;
}

/// The drain documented above (`drain_query_stream` is its grid-mode test
/// wrapper) with the row/cell policy given by `spill`: the grid tracker cuts
/// oversized cells to previews and withholds rows past the threshold into a
/// spill file; [`SpillTracker::streaming_full_values`] forwards everything
/// whole.
#[cfg(not(target_arch = "wasm32"))]
async fn drain_query_stream_with(
    mut subscription: EventSubscription,
    mut rows_rx: RowReceiver,
    event_tx: mpsc::Sender<QueryEvent>,
    mut spill: SpillTracker,
) {
    use tokio::sync::broadcast::error::RecvError;

    let mut events_done = false;
    let mut rows_done = false;
    let mut current_result_set = 0usize;
    // The terminal event, held back until all rows have been forwarded. The
    // producer drops both channels right after publishing it, so deferral
    // adds no latency.
    let mut deferred_terminal: Option<QueryEvent> = None;
    // Row batches that arrived before their `ResultSetStarted` lifecycle
    // event was consumed. Lifecycle events and rows travel on separate
    // channels, and consumers (the results view) drop `Rows` for an index
    // they have not seen a `ResultSet` for — so out-of-order batches are
    // stashed here and flushed right after their `ResultSet` is forwarded.
    let mut pending_rows: HashMap<usize, Vec<Vec<Vec<CellValue>>>> = HashMap::new();

    loop {
        // `biased` polls the lifecycle branch first. The producer always
        // publishes `ResultSetStarted` before sending that set's rows, so
        // draining lifecycle events preferentially preserves the
        // ResultSet-before-Rows ordering that a fair (random) select breaks
        // roughly half the time.
        tokio::select! {
            biased;
            event = subscription.recv(), if !events_done => match event {
                Ok(event) => {
                    let outgoing = match event.payload {
                        EventPayload::QueryStarted { .. } => Some(QueryEvent::Started),
                        EventPayload::ResultSetStarted { result_set_index, columns, .. } => {
                            current_result_set = result_set_index;
                            spill.record_columns(result_set_index, columns.clone());
                            Some(QueryEvent::ResultSet { index: result_set_index, columns })
                        }
                        EventPayload::RowCount { rows_affected, .. } => {
                            Some(QueryEvent::RowCount { index: current_result_set, rows_affected })
                        }
                        EventPayload::Message { text, .. } => {
                            spill.messages.push(text.clone());
                            Some(QueryEvent::Message { text })
                        }
                        EventPayload::DatabaseChanged { name, .. } => {
                            Some(QueryEvent::DatabaseChanged { name })
                        }
                        EventPayload::ServerStatistics { statistics, .. } => {
                            Some(QueryEvent::ServerStatistics { statistics: Box::new(statistics) })
                        }
                        EventPayload::ResultVisualization { result_set_index, visualization, .. } => {
                            Some(QueryEvent::Visualization { index: result_set_index, visualization })
                        }
                        EventPayload::Error { error } => {
                            spill.error = Some(error.clone());
                            deferred_terminal = Some(QueryEvent::Error { message: error });
                            None
                        }
                        EventPayload::QueryCompleted { elapsed_ms, .. } => {
                            spill.elapsed_ms = Some(elapsed_ms as i64);
                            deferred_terminal = Some(QueryEvent::Completed { elapsed_ms });
                            None
                        }
                        EventPayload::QueryCancelled { .. } => {
                            deferred_terminal = Some(QueryEvent::Cancelled);
                            None
                        }
                        // Connection/explorer events are irrelevant on the query path.
                        _ => None,
                    };
                    let flush_for = match &outgoing {
                        Some(QueryEvent::ResultSet { index, .. }) => Some(*index),
                        _ => None,
                    };
                    if let Some(ev) = outgoing
                        && event_tx.send(ev).await.is_err() {
                            return;
                    }
                    // Flush any row batches that raced ahead of this
                    // result set's lifecycle event.
                    if let Some(index) = flush_for
                        && let Some(batches) = pending_rows.remove(&index)
                    {
                        for rows in batches {
                            if spill.handle_rows(index, rows, &event_tx).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => events_done = true,
            },
            batch = rows_rx.recv(), if !rows_done => match batch {
                Some(batch) => {
                    let index = batch.result_set_index;
                    if spill.columns_by_index.contains_key(&index) {
                        if spill.handle_rows(index, batch.rows, &event_tx).await.is_err() {
                            return;
                        }
                    } else {
                        // ResultSetStarted not seen yet — hold the batch so
                        // the consumer never sees Rows before its ResultSet.
                        pending_rows.entry(index).or_default().push(batch.rows);
                    }
                }
                None => rows_done = true,
            },
            else => break,
        }

        if events_done && rows_done {
            break;
        }
    }

    // Flush anything still pending (a producer that died between publishing
    // rows and its lifecycle event) so data is at least not lost silently.
    for (index, batches) in pending_rows {
        for rows in batches {
            if spill.handle_rows(index, rows, &event_tx).await.is_err() {
                return;
            }
        }
    }

    if let Some(manifest) = spill.into_manifest() {
        let _ = event_tx.send(QueryEvent::SpillManifest { manifest }).await;
    }

    // Terminal event last, always — the deferred one from the producer, or a
    // synthetic Cancelled when the producer died without publishing one.
    let terminal = deferred_terminal.unwrap_or(QueryEvent::Cancelled);
    let _ = event_tx.send(terminal).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{EventBus, EventPayload, SessionId, row_channel};

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn manual_commit_refusal_displays_the_capability_prefix_once() {
        let error = manual_commit_unavailable();
        assert_eq!(
            error.to_string(),
            "Server capability not supported: Manual commit mode is not available for this query service"
        );
        assert_eq!(
            error.message().fallback(),
            "Manual commit mode is not available for this query service"
        );
    }

    /// Otherwise the statement ran on another connection, committed at once,
    /// and Commit reported changes that were gone as committed.
    #[tokio::test]
    async fn nothing_runs_or_commits_for_a_transaction_that_is_gone() {
        let profile = sqlite_memory_profile();
        let queries = DefaultQueryExecutor::new();
        let key = crate::tds_pool::TdsPool::pinned_key("tab", &profile);
        let lose = async || {
            let client = sqlly_engines::sqlite::open_client(&profile).await.unwrap();
            queries.pinned.open(
                key.clone(),
                manual_tx::PinnedClient::Sqlite(client),
                "home".into(),
            );
            drop(queries.pinned.take(&key).unwrap().expect("open"));
        };
        lose().await;
        let mut events = queries
            .execute_in_session(&profile, Some("tab"), "SELECT 1", 4)
            .await
            .unwrap()
            .events;
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            seen.push(event);
        }
        assert!(
            matches!(&seen[..], [QueryEvent::Error { message }] if message.contains("was not run")),
            "{seen:?}"
        );

        let commit = queries
            .end_manual_transaction(&profile, "tab", TransactionEnd::Commit)
            .await;
        assert!(commit.is_err_and(|error| error.to_string().contains("Nothing was committed")));
        assert_eq!(queries.manual_transaction_state(&profile, "tab"), None);

        lose().await;
        queries
            .end_manual_transaction(&profile, "tab", TransactionEnd::Rollback)
            .await
            .expect("there is nothing left to roll back");
    }

    fn sqlite_memory_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "sqlite-test",
            ":memory:",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::Sqlite;
        profile
    }

    #[tokio::test]
    async fn a_failed_run_says_whether_the_database_answered() {
        let executor = DefaultQueryExecutor::new();
        let mut gone = sqlite_memory_profile();
        gone.server = "/no/such/folder/shop.sqlite".into();
        for (profile, failure) in [
            (sqlite_memory_profile(), RunFailure::Answered),
            (gone, RunFailure::Unknown),
        ] {
            let sql = "UPDATE missing SET a = 1";
            let mut run = executor.execute(&profile, sql, 4).await.unwrap();
            let failed = loop {
                match run.events.recv().await.expect("an end") {
                    QueryEvent::Error { .. } => break executor.run_failure(&run.task_id),
                    QueryEvent::Completed { .. } => panic!("it has to fail"),
                    _ => {}
                }
            };
            assert_eq!(failed, Some(failure));
        }
    }

    /// Collect every `Rows` cell and every `TruncatedCells` entry of a run.
    async fn drain_cells(mut handle: QueryHandle) -> (Vec<CellValue>, usize) {
        let mut cells = Vec::new();
        let mut cut = 0usize;
        while let Some(event) = handle.events.recv().await {
            match event {
                QueryEvent::Rows { rows, .. } => cells.extend(rows.into_iter().flatten()),
                QueryEvent::TruncatedCells { cells: c, .. } => cut += c.len(),
                QueryEvent::Completed { .. } => break,
                QueryEvent::Error { message } => panic!("query failed: {message}"),
                _ => {}
            }
        }
        (cells, cut)
    }

    /// Grid runs cut a 20 KiB cell to its 8 KiB preview and say so; a
    /// full-values run (exports, CLI) delivers the same cell whole.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_values_run_delivers_a_20_kib_cell_whole() {
        let sql = "SELECT replace(hex(zeroblob(10240)), '00', 'ab') AS body";
        let executor = DefaultQueryExecutor::new();
        let profile = sqlite_memory_profile();

        let preview = executor.execute(&profile, sql, 8).await.unwrap();
        let (cells, cut) = drain_cells(preview).await;
        assert_eq!(cut, 1, "the grid path reports the cut");
        let CellValue::String(text) = &cells[0] else {
            panic!("expected text, got {:?}", cells[0]);
        };
        assert_eq!(text.len(), 8 * 1024);

        let full = executor
            .execute_full_values(&profile, None, sql, 8)
            .await
            .unwrap();
        let (cells, cut) = drain_cells(full).await;
        assert_eq!(cut, 0, "nothing is cut for an export");
        assert_eq!(cells, vec![CellValue::String("ab".repeat(10 * 1024))]);
    }

    /// A full-values run forwards every row even past the spill threshold, so
    /// streaming consumers (dumps, transfers) that never read a spill file
    /// cannot lose the tail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn full_values_run_forwards_rows_past_the_spill_threshold() {
        let total = SPILL_ROW_THRESHOLD + 5_000;
        let sql = format!(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < {total}) SELECT x FROM c"
        );
        let executor = DefaultQueryExecutor::new();
        let mut handle = executor
            .execute_full_values(&sqlite_memory_profile(), None, &sql, 16)
            .await
            .unwrap();
        let mut rows = 0usize;
        while let Some(event) = handle.events.recv().await {
            match event {
                QueryEvent::Rows { rows: batch, .. } => rows += batch.len(),
                QueryEvent::SpillManifest { .. } => panic!("nothing may be withheld"),
                QueryEvent::Completed { .. } => break,
                QueryEvent::Error { message } => panic!("query failed: {message}"),
                _ => {}
            }
        }
        assert_eq!(rows, total);
    }

    /// A statement that outruns the profile's statement timeout is cancelled
    /// server-side (SQLite interrupt here) and reported as a timeout — the
    /// stream terminates promptly instead of running the full computation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn statement_timeout_cancels_and_reports_timeout() {
        let mut profile = sqlite_memory_profile();
        profile.statement_timeout_seconds = Some(1);
        let executor = DefaultQueryExecutor::new();
        let started = std::time::Instant::now();
        let mut handle = executor
            .execute(
                &profile,
                // CPU-bound recursive CTE that would run far longer than the
                // 1s ceiling if left alone.
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 500000000) SELECT count(*) FROM c;",
                32,
            )
            .await
            .unwrap();

        let mut error_message = None;
        while let Some(event) = handle.events.recv().await {
            if let QueryEvent::Error { message } = event {
                error_message = Some(message);
            }
        }
        let message = error_message.expect("the timed-out query must report an error");
        assert!(
            message.to_ascii_lowercase().contains("timeout"),
            "expected a timeout error, got: {message}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "the stream must end promptly after the ceiling, took {:?}",
            started.elapsed()
        );
    }

    /// The whole native pipeline, no mocks: engine dispatch picks the SQLite
    /// driver, the driver streams over EventBus + RowChannel, the drain maps
    /// onto QueryEvents — exactly what the GPUI grid consumes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn executor_runs_sqlite_end_to_end() {
        let executor = DefaultQueryExecutor::new();
        let mut handle = executor
            .execute(
                &sqlite_memory_profile(),
                "CREATE TABLE t (id INTEGER, name TEXT);\n\
                 INSERT INTO t VALUES (1, 'a'), (2, 'b');\n\
                 SELECT id, name FROM t ORDER BY id;",
                32,
            )
            .await
            .unwrap();

        let mut row_count = 0usize;
        let mut result_set_columns: Option<Vec<ResultColumn>> = None;
        let mut completed = false;
        while let Some(event) = handle.events.recv().await {
            match event {
                QueryEvent::ResultSet { columns, .. } => result_set_columns = Some(columns),
                QueryEvent::Rows { rows, .. } => row_count += rows.len(),
                QueryEvent::Completed { .. } => completed = true,
                QueryEvent::Error { message } => panic!("unexpected error: {message}"),
                _ => {}
            }
        }
        let columns = result_set_columns.expect("result set metadata");
        assert_eq!(columns[0].name, "id");
        assert_eq!(row_count, 2);
        assert!(completed, "terminal Completed event must arrive");
    }

    /// Cancel fires the backend's server-side hook (SQLite interrupt) and
    /// aborts the producer: the caller sees a terminal event promptly even
    /// though the statement would otherwise run forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_interrupts_a_running_sqlite_statement() {
        let executor = DefaultQueryExecutor::new();
        let mut handle = executor
            .execute(
                &sqlite_memory_profile(),
                "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c) \
                 SELECT count(*) FROM c",
                32,
            )
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some(event) = handle.events.recv().await {
                if matches!(event, QueryEvent::Started) {
                    return;
                }
            }
            panic!("event stream closed before query started");
        })
        .await
        .expect("query must start within 1s");
        executor.cancel(&handle.task_id).await.unwrap();

        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = handle.events.recv().await {
                match event {
                    QueryEvent::Cancelled | QueryEvent::Error { .. } => return Some(event),
                    QueryEvent::Completed { .. } => panic!("must not complete"),
                    _ => {}
                }
            }
            None
        })
        .await
        .expect("terminal event must arrive promptly after cancel");
        assert!(terminal.is_some(), "stream ended without a terminal event");
    }

    // Regression (HeidiSQL #2426, https://github.com/HeidiSQL/HeidiSQL/issues/2426):
    // cancelling a heavy query and re-running it on the same executor works
    // every time; nothing left over from the cancel trips the next run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rerun_after_cancel_runs_cleanly() {
        const HEAVY: &str = "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM c) \
                             SELECT count(*) FROM c";
        let executor = DefaultQueryExecutor::new();
        let profile = sqlite_memory_profile();
        let wait = std::time::Duration::from_secs(5);
        let mut ids = std::collections::HashSet::new();
        for _ in 0..3 {
            let mut handle = executor.execute(&profile, HEAVY, 32).await.unwrap();
            assert!(ids.insert(handle.task_id.clone()), "fresh task id per run");
            tokio::time::timeout(wait, async {
                while let Some(event) = handle.events.recv().await {
                    if matches!(event, QueryEvent::Started) {
                        return;
                    }
                }
                panic!("event stream closed before query started");
            })
            .await
            .expect("query must start");
            executor.cancel(&handle.task_id).await.unwrap();
            let terminal = tokio::time::timeout(wait, async {
                while let Some(event) = handle.events.recv().await {
                    match event {
                        QueryEvent::Cancelled | QueryEvent::Error { .. } => return true,
                        QueryEvent::Completed { .. } => panic!("must not complete"),
                        _ => {}
                    }
                }
                false
            })
            .await
            .expect("terminal event after cancel");
            assert!(terminal);
        }

        let mut handle = executor
            .execute(&profile, "SELECT 42 AS answer", 32)
            .await
            .unwrap();
        let mut rows = Vec::new();
        let completed = tokio::time::timeout(wait, async {
            while let Some(event) = handle.events.recv().await {
                match event {
                    QueryEvent::Rows { rows: batch, .. } => rows.extend(batch),
                    QueryEvent::Completed { .. } => return true,
                    QueryEvent::Error { message } => panic!("rerun failed: {message}"),
                    _ => {}
                }
            }
            false
        })
        .await
        .expect("rerun completes");
        assert!(completed);
        assert_eq!(rows, vec![vec![CellValue::I64(42)]]);
    }

    /// Engines without a native driver fail with a capability error, not a
    /// protocol mismatch or a hang.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn executor_reports_missing_driver_as_error_event() {
        let executor = DefaultQueryExecutor::new();
        let mut profile = sqlite_memory_profile();
        profile.database_type = sqlly_core::DatabaseType::Db2;
        let mut handle = executor.execute(&profile, "SELECT 1", 8).await.unwrap();

        let mut error_message = None;
        while let Some(event) = handle.events.recv().await {
            if let QueryEvent::Error { message } = event {
                error_message = Some(message);
            }
        }
        let message = error_message.expect("error event");
        assert!(message.contains("no driver yet"), "got: {message}");
        assert!(message.contains("Db2"), "got: {message}");
    }

    /// Publishes a synthetic multi-result-set query onto an EventBus + RowChannel
    /// and asserts the drain maps it onto the expected QueryEvent sequence
    /// (Started → ResultSet → Rows → RowCount → Completed).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_maps_event_bus_and_rows_to_query_events() {
        let events = EventBus::new(64);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(8);
        let (event_tx, mut event_rx) = mpsc::channel::<QueryEvent>(32);

        let session = SessionId::new();
        let producer = tokio::spawn(async move {
            events
                .publish(EventPayload::QueryStarted {
                    session_id: session.clone(),
                })
                .unwrap();
            events
                .publish(EventPayload::ResultSetStarted {
                    session_id: session.clone(),
                    result_set_index: 0,
                    columns: vec![ResultColumn {
                        name: "id".into(),
                        data_type: "int".into(),
                        nullable: false,
                    }],
                })
                .unwrap();
            rows_tx
                .send(sqlly_core::RowBatch::new(
                    session.clone(),
                    0,
                    vec![vec![CellValue::I64(1)], vec![CellValue::I64(2)]],
                ))
                .await
                .unwrap();
            drop(rows_tx);
            events
                .publish(EventPayload::RowCount {
                    session_id: session.clone(),
                    rows_affected: 2,
                })
                .unwrap();
            events
                .publish(EventPayload::QueryCompleted {
                    session_id: session,
                    elapsed_ms: 42,
                })
                .unwrap();
        });

        drain_query_stream(subscription, rows_rx, event_tx).await;
        producer.await.unwrap();

        let collected: Vec<QueryEvent> =
            std::iter::from_fn(|| futures::executor::block_on(async { event_rx.recv().await }))
                .take(10)
                .collect();

        let kinds: Vec<&str> = collected.iter().map(kind_of).map(Option::unwrap).collect();

        // Started must be first (it's the first event published).
        assert_eq!(kinds.first(), Some(&"Started"), "Started must be first");

        // ResultSet must come before both Rows and RowCount (same result set).
        let rs_pos = kinds
            .iter()
            .position(|k| *k == "ResultSet")
            .expect("ResultSet must be present");
        let rows_pos = kinds
            .iter()
            .position(|k| *k == "Rows")
            .expect("Rows must be present");
        let rowcount_pos = kinds
            .iter()
            .position(|k| *k == "RowCount")
            .expect("RowCount must be present");
        assert!(
            rs_pos < rows_pos && rs_pos < rowcount_pos,
            "ResultSet must precede Rows and RowCount"
        );

        // All five events must be present, and Completed must be the LAST
        // event — the drain defers the terminal until every row batch has
        // been flushed, so collect-until-Completed consumers never lose rows.
        assert!(kinds.contains(&"Started"));
        assert!(kinds.contains(&"ResultSet"));
        assert!(kinds.contains(&"Rows"));
        assert!(kinds.contains(&"RowCount"));
        assert_eq!(
            kinds.last(),
            Some(&"Completed"),
            "Completed must be terminal, got {kinds:?}"
        );
    }

    /// Regression: a fast query queues `ResultSetStarted` / `RowCount` /
    /// `QueryCompleted` on the lifecycle bus while its row batch is still
    /// sitting in the row channel. The biased drain loop consumes lifecycle
    /// events first, so without terminal deferral it forwarded `Completed`
    /// before `Rows` — and every collect-until-Completed consumer (metadata
    /// lists → schema explorer + intellisense catalog, value lookup,
    /// showplan) silently received ZERO rows. Everything is queued before
    /// the drain starts, making the inversion deterministic.
    #[tokio::test]
    async fn drain_defers_terminal_until_rows_are_flushed() {
        let events = EventBus::new(64);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(8);
        let (event_tx, mut event_rx) = mpsc::channel::<QueryEvent>(32);

        let session = SessionId::new();
        events
            .publish(EventPayload::QueryStarted {
                session_id: session.clone(),
            })
            .unwrap();
        events
            .publish(EventPayload::ResultSetStarted {
                session_id: session.clone(),
                result_set_index: 0,
                columns: vec![ResultColumn {
                    name: "name".into(),
                    data_type: "nvarchar".into(),
                    nullable: true,
                }],
            })
            .unwrap();
        rows_tx
            .send(sqlly_core::RowBatch::new(
                session.clone(),
                0,
                vec![vec![CellValue::String("dbo".into())]],
            ))
            .await
            .unwrap();
        events
            .publish(EventPayload::RowCount {
                session_id: session.clone(),
                rows_affected: 1,
            })
            .unwrap();
        events
            .publish(EventPayload::QueryCompleted {
                session_id: session,
                elapsed_ms: 0,
            })
            .unwrap();
        drop(rows_tx);
        drop(events);

        drain_query_stream(subscription, rows_rx, event_tx).await;

        let mut collected = Vec::new();
        while let Some(ev) = event_rx.recv().await {
            collected.push(ev);
        }
        let kinds: Vec<&str> = collected.iter().map(kind_of).map(Option::unwrap).collect();

        assert_eq!(
            kinds.last(),
            Some(&"Completed"),
            "terminal must be last, got {kinds:?}"
        );
        let rows_pos = kinds
            .iter()
            .position(|k| *k == "Rows")
            .expect("rows must be forwarded");
        let completed_pos = kinds.iter().position(|k| *k == "Completed").unwrap();
        assert!(
            rows_pos < completed_pos,
            "rows must precede Completed, got {kinds:?}"
        );

        // The exact consumer pattern this guards: stop at Completed and keep
        // whatever rows arrived — which must be all of them.
        let mut rows_seen = 0usize;
        for ev in &collected {
            match ev {
                QueryEvent::Rows { rows, .. } => rows_seen += rows.len(),
                QueryEvent::Completed { .. } => break,
                _ => {}
            }
        }
        assert_eq!(
            rows_seen, 1,
            "a collect-until-Completed consumer must see the rows"
        );
    }

    /// Regression: a row batch that reaches the drain BEFORE its
    /// `ResultSetStarted` lifecycle event must still be forwarded AFTER the
    /// `ResultSet` event. Consumers drop `Rows` for an unknown result-set
    /// index, so forwarding out of order silently lost the entire result
    /// body ("query completes but no rows render").
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drain_holds_rows_that_arrive_before_result_set_event() {
        let events = EventBus::new(64);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(8);
        let (event_tx, mut event_rx) = mpsc::channel::<QueryEvent>(32);

        let session = SessionId::new();
        let producer = tokio::spawn(async move {
            // Rows first — the drain has nothing on the lifecycle bus yet, so
            // it must stash this batch instead of forwarding it.
            rows_tx
                .send(sqlly_core::RowBatch::new(
                    session.clone(),
                    0,
                    vec![vec![CellValue::I64(1)], vec![CellValue::I64(2)]],
                ))
                .await
                .unwrap();
            // Give the drain time to consume the batch before the lifecycle
            // event exists at all.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            events
                .publish(EventPayload::ResultSetStarted {
                    session_id: session.clone(),
                    result_set_index: 0,
                    columns: vec![ResultColumn {
                        name: "id".into(),
                        data_type: "int".into(),
                        nullable: false,
                    }],
                })
                .unwrap();
            events
                .publish(EventPayload::QueryCompleted {
                    session_id: session,
                    elapsed_ms: 1,
                })
                .unwrap();
            drop(rows_tx);
        });

        drain_query_stream(subscription, rows_rx, event_tx).await;
        producer.await.unwrap();

        let mut collected = Vec::new();
        while let Some(ev) = event_rx.recv().await {
            collected.push(ev);
        }
        let kinds: Vec<&str> = collected.iter().map(kind_of).map(Option::unwrap).collect();

        let rs_pos = kinds
            .iter()
            .position(|k| *k == "ResultSet")
            .expect("ResultSet must be present");
        let rows_pos = kinds
            .iter()
            .position(|k| *k == "Rows")
            .expect("Rows must be forwarded, not dropped");
        assert!(
            rs_pos < rows_pos,
            "ResultSet must precede Rows even when the batch arrives first (got {kinds:?})"
        );
        // The forwarded batch must carry the data.
        let rows_ok = collected
            .iter()
            .any(|ev| matches!(ev, QueryEvent::Rows { index: 0, rows } if rows.len() == 2));
        assert!(rows_ok, "the stashed batch must be flushed intact");
    }

    /// When the producer is dropped without publishing a terminal event, the
    /// drain must emit a synthetic `Cancelled` so the consumer always sees a
    /// terminal frame.
    #[tokio::test]
    async fn drain_emits_cancelled_when_no_terminal_event() {
        let events = EventBus::new(64);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(8);
        let (event_tx, mut event_rx) = mpsc::channel::<QueryEvent>(32);

        // Publish a start but never a completion, then drop everything.
        events
            .publish(EventPayload::QueryStarted {
                session_id: SessionId::new(),
            })
            .unwrap();
        drop(rows_tx);
        drop(events);

        drain_query_stream(subscription, rows_rx, event_tx).await;

        let mut collected = Vec::new();
        while let Some(ev) = event_rx.recv().await {
            collected.push(ev);
        }
        let kinds: Vec<&str> = collected.iter().map(kind_of).map(Option::unwrap).collect();
        assert_eq!(
            kinds,
            vec!["Started", "Cancelled"],
            "missing terminal must synthesize Cancelled"
        );
    }

    /// When the consumer drops the receiver mid-stream, the drain stops and
    /// does not panic.
    #[tokio::test]
    async fn drain_stops_cleanly_when_consumer_drops_receiver() {
        let events = EventBus::new(64);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(8);
        let (event_tx, event_rx) = mpsc::channel::<QueryEvent>(2);
        drop(event_rx);

        // Publish a start event so the drain tries to send and discovers the
        // closed receiver.
        events
            .publish(EventPayload::QueryStarted {
                session_id: SessionId::new(),
            })
            .unwrap();
        drop(rows_tx);
        drop(events);

        // Should complete without hanging or panicking.
        drain_query_stream(subscription, rows_rx, event_tx).await;
    }

    /// When the producer publishes an `Error` event (as it now does when
    /// `execute_on_client` returns `Err` without publishing events itself —
    /// e.g. tiberius' `simple_query` failing at `forward_to_metadata` for a
    /// SQL syntax error), the drain must emit `QueryEvent::Error`, NOT
    /// synthesize `QueryEvent::Cancelled`.
    #[tokio::test]
    async fn drain_emits_error_not_cancelled_when_error_published() {
        let events = EventBus::new(64);
        let subscription = events.subscribe();
        let (rows_tx, rows_rx) = row_channel(8);
        let (event_tx, mut event_rx) = mpsc::channel::<QueryEvent>(32);

        // Simulate the producer: no QueryStarted, just an Error published
        // (mirroring the fix path where execute_on_client returns Err and
        // the producer publishes EventPayload::Error).
        events
            .publish(EventPayload::Error {
                error: "syntax error near 'SELET'".to_string(),
            })
            .unwrap();
        drop(rows_tx);
        drop(events);

        drain_query_stream(subscription, rows_rx, event_tx).await;

        let mut collected = Vec::new();
        while let Some(ev) = event_rx.recv().await {
            collected.push(ev);
        }
        let kinds: Vec<&str> = collected.iter().map(kind_of).map(Option::unwrap).collect();
        assert_eq!(
            kinds,
            vec!["Error"],
            "Error event must produce QueryEvent::Error, not Cancelled"
        );
        if let QueryEvent::Error { message } = &collected[0] {
            assert!(
                message.contains("syntax error"),
                "error message must survive"
            );
        } else {
            panic!("first event must be Error");
        }
    }

    fn kind_of(ev: &QueryEvent) -> Option<&'static str> {
        match ev {
            QueryEvent::Started => Some("Started"),
            QueryEvent::ResultSet { .. } => Some("ResultSet"),
            QueryEvent::Rows { .. } => Some("Rows"),
            QueryEvent::TruncatedCells { .. } => Some("TruncatedCells"),
            QueryEvent::RowCount { .. } => Some("RowCount"),
            QueryEvent::RowsProgress { .. } => Some("RowsProgress"),
            QueryEvent::SpillWindow { .. } => Some("SpillWindow"),
            QueryEvent::Message { .. } => Some("Message"),
            QueryEvent::DatabaseChanged { .. } => Some("DatabaseChanged"),
            QueryEvent::ServerStatistics { .. } => Some("ServerStatistics"),
            QueryEvent::Visualization { .. } => Some("Visualization"),
            QueryEvent::Error { .. } => Some("Error"),
            QueryEvent::Completed { .. } => Some("Completed"),
            QueryEvent::Cancelled => Some("Cancelled"),
            QueryEvent::SpillManifest { .. } => Some("SpillManifest"),
        }
    }
}

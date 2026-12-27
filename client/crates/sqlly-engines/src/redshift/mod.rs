//! # Amazon Redshift driver
//!
//! Provisioned clusters and Serverless workgroups over the PostgreSQL wire
//! protocol, in the other drivers' shape: [`open_client`],
//! [`execute_on_client`], [`query_rows_on_client`], [`cancel_handle`] and
//! [`RedshiftTransport`]. The connection, TLS, SSH tunnel and cancel request
//! come from [`crate::pg`]. What differs lives here:
//!
//! - a text is sent one statement at a time, the same pieces the safety gates
//!   judged, so a cancel stops the rest and an error has a place in the text;
//! - column types come from the row description, with no extra prepare, and
//!   values keep the server's exact text (see [`types`]);
//! - `client_protocol_version` is never sent. Without it the server answers
//!   in the plain PostgreSQL format the shared library reads;
//! - results are streamed and the socket is only read as fast as the grid
//!   takes rows, so a large result needs neither a cursor nor paging;
//! - a statement whose reader is gone is cancelled on the server, and a
//!   connection lost after a statement was sent is reported as "outcome
//!   unknown" and never retried: on Serverless a second run is a second bill;
//! - after a user's run, [`statistics`] reads its own row of
//!   `sys_query_history` once.

#![forbid(unsafe_code)]

pub mod error;
pub mod plan;
pub mod statistics;
pub mod types;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use parking_lot::Mutex;
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseSummary, DatabaseType,
    DisplayMessage, EventBus, EventPayload, MaterializedResultSet, ResultColumn, RowSender,
    SecretProvider, SecretRef, SessionId, StudioError, StudioResult, WarehouseAuth,
};
use sqlly_intel::metadata::MetadataQuery;
use sqlly_intel::metadata::redshift_dialect::redshift_sql;
use sqlly_lang::seclex::execution_units;
use tokio_postgres::SimpleQueryMessage;
use tokio_util::sync::CancellationToken;

use crate::driver::QueryStreamer;
pub use crate::driver::{ConnectionService, SqlTransport};
use crate::pg::{self, PgCancelHandle, PgClient};
use error::{CANCELLED, ServerError, explain_sign_in};
use plan::{Origin, Role, UseTarget};
use statistics::{Executed, NamedRow};

/// Both deployments create this database, so it is there to sign in to when
/// the profile names none.
pub const DEFAULT_DATABASE: &str = "dev";

/// How long a cancel waits for the statement to end before trying harder,
/// and how long an abandoned result is drained before its connection is
/// given up.
const CANCEL_WAIT: Duration = Duration::from_secs(5);
/// The statistics are worth a short wait, not a stuck run.
const STATISTICS_WAIT: Duration = Duration::from_secs(3);

/// Async callback that returns a refreshed [`ConnectionProfile`] (e.g. with
/// freshly minted temporary Redshift IAM credentials) before opening a
/// fallback `pg_cancel_backend` connection.
pub type CredentialRefresher = Arc<
    dyn Fn(
            ConnectionProfile,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = StudioResult<ConnectionProfile>> + Send>,
        > + Send
        + Sync,
>;

/// A live Redshift session.
pub struct RedshiftClient {
    pg: PgClient,
    run: Arc<RunState>,
    /// Kept for the second session a stubborn cancel may need.
    profile: ConnectionProfile,
    /// Optional refresher for expired temporary IAM credentials during fallback cancel.
    credential_refresher: Option<CredentialRefresher>,
}

/// State shared with the cancel handle.
struct RunState {
    running: Mutex<Option<Running>>,
    /// False once the session can no longer be handed to another run.
    reusable: AtomicBool,
    /// True while a text of several statements is part way through. One that
    /// stops there may leave a transaction open, so its session is not kept.
    part_way: AtomicBool,
}

impl Default for RunState {
    fn default() -> Self {
        Self {
            running: Mutex::new(None),
            reusable: AtomicBool::new(true),
            part_way: AtomicBool::new(false),
        }
    }
}

#[derive(Clone)]
struct Running {
    session_id: SessionId,
    /// The user asked to stop.
    cancelled: CancellationToken,
    /// The server did not stop; the driver stops reading.
    abandoned: CancellationToken,
    /// The run is over, however it ended.
    ended: CancellationToken,
}

/// Marks the run as ended when it is dropped, which also covers a run whose
/// future is dropped half way.
struct RunGuard {
    state: Arc<RunState>,
    running: Running,
}

impl RunGuard {
    fn start(state: &Arc<RunState>, session_id: SessionId) -> Self {
        let running = Running {
            session_id,
            cancelled: CancellationToken::new(),
            abandoned: CancellationToken::new(),
            ended: CancellationToken::new(),
        };
        *state.running.lock() = Some(running.clone());
        Self {
            state: state.clone(),
            running,
        }
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        *self.state.running.lock() = None;
        self.running.ended.cancel();
    }
}

/// Cancels the statement on the server unless it was seen to finish.
struct InFlight<'a> {
    state: &'a RunState,
    cancel: Option<PgCancelHandle>,
}

impl<'a> InFlight<'a> {
    fn new(client: &'a RedshiftClient) -> Self {
        Self {
            state: &client.run,
            cancel: Some(pg::cancel_handle(&client.pg)),
        }
    }

    fn finished(mut self) {
        self.cancel = None;
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let Some(cancel) = self.cancel.take() else {
            return;
        };
        self.state.reusable.store(false, Ordering::Release);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = tokio::time::timeout(CANCEL_WAIT, cancel.cancel()).await;
            });
        }
    }
}

impl RedshiftClient {
    /// Take back a session that [`Self::into_pooled`] gave to a pool.
    pub fn from_pooled(pg: PgClient, profile: &ConnectionProfile) -> Self {
        Self {
            pg,
            run: Arc::default(),
            profile: profile.clone(),
            credential_refresher: None,
        }
    }

    /// Attach an async credential refresher so fallback `pg_cancel_backend`
    /// cancels can mint fresh temporary IAM credentials when the original
    /// credentials have expired.
    pub fn with_credential_refresher(mut self, refresher: CredentialRefresher) -> Self {
        self.credential_refresher = Some(refresher);
        self
    }

    /// The connection, if another run may use it.
    pub fn into_pooled(self) -> Option<PgClient> {
        self.is_reusable().then_some(self.pg)
    }

    pub fn is_closed(&self) -> bool {
        self.pg.is_closed()
    }

    /// Whether the session is open and in the state it was opened in. `USE`,
    /// an unfinished statement and a closed socket all end that.
    pub fn is_reusable(&self) -> bool {
        self.run.reusable.load(Ordering::Acquire)
            && !self.run.part_way.load(Ordering::Acquire)
            && !self.pg.is_closed()
    }

    fn process_id(&self) -> i32 {
        self.pg.client.cancel_token().process_id()
    }
}

/// The profile to sign in with: a temporary IAM password becomes an ordinary
/// password login, which is what it is on the wire.
fn login_profile(profile: &ConnectionProfile) -> StudioResult<ConnectionProfile> {
    let mut login = profile.clone();
    if login
        .database
        .as_deref()
        .is_none_or(|name| name.trim().is_empty())
    {
        login.database = Some(DEFAULT_DATABASE.to_string());
    }
    let AuthenticationType::Warehouse(WarehouseAuth::RedshiftIam { .. }) = &profile.authentication
    else {
        return Ok(login);
    };
    let (Some(username), Some(password)) = (
        profile.runtime_database_user.clone(),
        profile.runtime_cloud_iam_token.clone(),
    ) else {
        return Err(StudioError::AuthenticationMessage(DisplayMessage::new(
            "services.redshift.sign_in.iam_missing",
            "Authentication failed: there is no temporary Amazon Redshift password for this connection. Connect again from SQLly to request one.",
        )));
    };
    login.authentication = AuthenticationType::SqlLogin {
        username,
        secret_ref: SecretRef {
            provider: SecretProvider::InMemory,
            key: password,
        },
    };
    login.runtime_cloud_iam_token = None;
    login.runtime_database_user = None;
    Ok(login)
}

/// [`login_profile`] for a profile that may be dialled.
fn checked_login_profile(profile: &ConnectionProfile) -> StudioResult<ConnectionProfile> {
    match profile.validate_warehouse().into_iter().next() {
        Some(problem) => Err(StudioError::InvalidProfile(problem)),
        None => login_profile(profile),
    }
}

/// Open a session. A temporary IAM password is only ever sent to an AWS
/// Redshift host over verified TLS.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<RedshiftClient> {
    open(profile, &checked_login_profile(profile)?).await
}

/// [`open_client`] for the scripted servers of the tests. It refuses anything
/// but this machine, so it cannot carry a credential elsewhere.
#[doc(hidden)]
pub async fn open_loopback_client(profile: &ConnectionProfile) -> StudioResult<RedshiftClient> {
    if profile.server != "127.0.0.1" {
        return Err(StudioError::InvalidProfile(
            "only a loopback server may be opened this way".into(),
        ));
    }
    open(profile, &login_profile(profile)?).await
}

async fn open(
    profile: &ConnectionProfile,
    login: &ConnectionProfile,
) -> StudioResult<RedshiftClient> {
    // A failed sign-in is not tried again: five failures lock the account.
    let pg = pg::open_client(login).await.map_err(explain_sign_in)?;
    // Without this the server rounds REAL and DOUBLE PRECISION to 6 and 15
    // digits when it prints them.
    if let Err(error) = pg::execute_batch_on_client(&pg, "SET extra_float_digits TO 2").await {
        tracing::debug!(%error, "redshift kept its default float digits");
    }
    Ok(RedshiftClient::from_pooled(pg, profile))
}

/// Why a statement did not finish.
enum Failure {
    Server(Box<ServerError>),
    /// The connection ended. `sent`: the statement may have reached the
    /// server.
    Lost {
        detail: String,
        sent: bool,
    },
    /// The user stopped waiting before the server answered.
    Abandoned,
    Studio(StudioError),
}

impl From<StudioError> for Failure {
    fn from(error: StudioError) -> Self {
        Failure::Studio(error)
    }
}

fn failure(error: tokio_postgres::Error) -> Failure {
    match error.as_db_error() {
        Some(db) => Failure::Server(Box::new(db.into())),
        None => Failure::Lost {
            detail: pg::error_with_causes(&error),
            sent: true,
        },
    }
}

fn column(column: &tokio_postgres::SimpleColumn) -> (ResultColumn, types::CellKind) {
    let declared = types::column_type(column.type_oid(), column.type_modifier());
    (
        ResultColumn {
            name: column.name().to_string(),
            data_type: declared.name,
            nullable: true,
        },
        declared.kind,
    )
}

fn cells(row: &tokio_postgres::SimpleQueryRow, kinds: &[types::CellKind]) -> Vec<CellValue> {
    (0..row.len())
        .map(|i| match row.get(i) {
            Some(text) => types::cell(text, kinds.get(i).copied().unwrap_or(types::CellKind::Text)),
            None => CellValue::Null,
        })
        .collect()
}

/// Run one statement and stream what it returns. Yields the row count.
async fn run_statement(
    client: &RedshiftClient,
    running: &Running,
    streamer: &mut QueryStreamer<'_>,
    statement: &str,
) -> Result<u64, Failure> {
    let in_flight = InFlight::new(client);
    let stream = match client.pg.client.simple_query_raw(statement).await {
        Ok(stream) => stream,
        // The connection task was already gone, so nothing left this machine.
        Err(error) => {
            in_flight.finished();
            return Err(Failure::Lost {
                detail: pg::error_with_causes(&error),
                sent: false,
            });
        }
    };
    tokio::pin!(stream);

    let mut kinds = Vec::new();
    let mut has_result_set = false;
    let mut rows = 0u64;
    loop {
        let deadline = streamer.pending_flush_deadline();
        let message = tokio::select! {
            biased;
            _ = running.abandoned.cancelled() => return Err(Failure::Abandoned),
            message = stream.next() => message,
            _ = sleep_until(deadline) => {
                streamer.flush_now().await;
                continue;
            }
        };
        for notice in client.pg.notices.drain() {
            streamer.message(notice)?;
        }
        let Some(message) = message else {
            break;
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => {
                if error.as_db_error().is_some() {
                    in_flight.finished();
                }
                return Err(failure(error));
            }
        };
        match message {
            SimpleQueryMessage::RowDescription(described) => {
                has_result_set = true;
                let (columns, described_kinds): (Vec<_>, Vec<_>) =
                    described.iter().map(column).unzip();
                kinds = described_kinds;
                streamer.begin_result_set(columns).await?;
            }
            SimpleQueryMessage::Row(row) => {
                rows += 1;
                // A paused grid holds this future, so a cancel has to be able
                // to interrupt it too.
                let wanted = tokio::select! {
                    biased;
                    _ = running.abandoned.cancelled() => return Err(Failure::Abandoned),
                    wanted = streamer.push_row(cells(&row, &kinds)) => wanted?,
                };
                if !wanted {
                    let stopped = tokio::time::timeout(CANCEL_WAIT, async {
                        let _ = pg::cancel_handle(&client.pg).cancel().await;
                        while stream.next().await.is_some() {}
                    })
                    .await;
                    if stopped.is_ok() {
                        in_flight.finished();
                    }
                    return Ok(rows);
                }
            }
            SimpleQueryMessage::CommandComplete(affected) => {
                if !has_result_set {
                    streamer.statement_completed(affected)?;
                }
                has_result_set = false;
            }
            _ => {}
        }
    }
    in_flight.finished();
    Ok(rows)
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Run a text on an open session, streaming results through the shared
/// driver contract. Applies the profile's safety policy first.
///
/// [`StudioError::Connection`], the one error callers retry on a new
/// connection, is returned only when no statement of the text was sent.
pub async fn execute_on_client(
    client: &RedshiftClient,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    // SQLly's own catalog reads are not wrapped: a denied view would abort
    // the wrapping transaction and take the fallback query with it. The
    // marker alone is not trusted, since anyone can type it.
    let catalog = plan::is_catalog(sql)
        && sqlly_intel::query::safety::redshift::first_violation(sql).is_none();
    let policed = if catalog {
        sql.to_string()
    } else {
        sqlly_intel::query::safety::apply_connection_policy_for(profile, sql)?
    };
    let units = execution_units(&policed, DatabaseType::Redshift);

    // Noticed before the first event is published, so a pooled caller can
    // still retry a session that died while it was idle.
    if client.pg.is_closed() {
        return Err(crate::driver::connection_lost("the session had ended"));
    }
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    let guard = RunGuard::start(&client.run, streamer.session_id().clone());
    let running = &guard.running;
    // Notices of work outside a run do not belong to this one.
    client.pg.notices.drain();

    let mut executed = Vec::new();
    let mut sent_any = false;
    // The outcome of the last catalog statement that ran.
    let mut failed: Option<StudioError> = None;
    let mut last_rows = 0u64;
    let last = units.len().saturating_sub(1);
    for (index, unit) in units.iter().enumerate() {
        if index > 0 && !catalog {
            client.run.part_way.store(true, Ordering::Release);
        }
        let role = if catalog {
            plan::role(&unit.text)
        } else {
            Role::Always
        };
        match role {
            Role::IfFailed if failed.is_none() => continue,
            Role::IfEmpty if failed.is_some() || last_rows > 0 => continue,
            _ => {}
        }
        if running.cancelled.is_cancelled() {
            return Err(StudioError::QueryCancelled);
        }
        let result_sets_before = streamer.next_result_set_index();
        let started = Instant::now();
        let result = run_statement(client, running, &mut streamer, &unit.text).await;
        if running.cancelled.is_cancelled() && result.is_err() {
            return Err(StudioError::QueryCancelled);
        }
        match result {
            Ok(rows) => {
                sent_any = true;
                failed = None;
                last_rows = rows;
            }
            Err(Failure::Server(error)) => {
                sent_any = true;
                let origin = Origin {
                    source: sql,
                    policed: &policed,
                    start: unit.start,
                    statement: &unit.text,
                };
                let position = error.position.and_then(|p| origin.source_position(p));
                let shown = StudioError::QueryExecution(error.render(position));
                // A fallback after some rows were shown would repeat them.
                let began = streamer.next_result_set_index() > result_sets_before;
                if !catalog || began || error.code == CANCELLED {
                    return Err(shown);
                }
                tracing::debug!(code = %error.code, "a redshift catalog view was refused");
                // The first refusal is the one worth reporting. A refused
                // IF_EMPTY look changes nothing: no rows was an answer.
                if role == Role::Always {
                    failed = Some(shown);
                }
                continue;
            }
            Err(Failure::Lost { detail, sent }) => {
                return Err(if sent {
                    StudioError::QueryExecution(format!(
                        "The connection to Amazon Redshift was lost while a statement was running: {detail}. SQLly does not know whether the statement finished on the server and did not run it again."
                    ))
                } else if sent_any {
                    StudioError::QueryExecution(format!(
                        "The connection to Amazon Redshift was lost: {detail}. The statements before this point ran; the rest were not sent."
                    ))
                } else {
                    crate::driver::connection_lost(detail)
                });
            }
            Err(Failure::Abandoned) => return Err(StudioError::QueryCancelled),
            Err(Failure::Studio(error)) => return Err(error),
        }
        if index == last {
            client.run.part_way.store(false, Ordering::Release);
        }
        if streamer.consumer_gone() {
            if index < last && !catalog {
                client.run.part_way.store(true, Ordering::Release);
            }
            break;
        }
        if let Some(target) = plan::use_target(&unit.text) {
            // The next run from a pool must not inherit the choice.
            client.run.reusable.store(false, Ordering::Release);
            let name = match target {
                UseTarget::Database(name) => name,
                UseTarget::Reset => signed_in_database(profile),
            };
            streamer.database_changed(name)?;
        }
        if !catalog && !plan::only_changes_session(&unit.text) {
            executed.push(Executed {
                statement: unit.text.clone(),
                client_ms: started.elapsed().as_secs_f64() * 1000.0,
            });
        }
    }
    if let Some(error) = failed {
        return Err(error);
    }
    if !executed.is_empty() && !streamer.consumer_gone() {
        streamer.flush_now().await;
        for statistics in collect_statistics(client, running, &executed).await {
            streamer.server_statistics(statistics)?;
        }
    }
    streamer.finish().await
}

fn signed_in_database(profile: &ConnectionProfile) -> String {
    profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_DATABASE)
        .to_string()
}

/// Collect per-statement statistics from `sys_query_history` (using exact
/// `LAST_USER_QUERY_ID()` / `PG_LAST_QUERY_ID()` lookup for single-statement
/// runs before falling back to text-prefix matching) and optionally enrich
/// with `sys_query_detail` spill and scan metrics.
async fn collect_statistics(
    client: &RedshiftClient,
    running: &Running,
    executed: &[Executed],
) -> Vec<sqlly_core::ServerStatistics> {
    let deadline = Instant::now() + STATISTICS_WAIT;
    let mut stats = if let [only] = executed {
        match exact_single_history(client, running, deadline).await {
            Some(row) => vec![statistics::statistics_for_row(Some(&row), only.client_ms)],
            None => {
                let rows = match query_stats(
                    client,
                    running,
                    &statistics::history_sql_with_capacity(1),
                    deadline,
                )
                .await
                {
                    Some(rows) => rows,
                    None => query_stats(client, running, &statistics::history_sql(1), deadline)
                        .await
                        .unwrap_or_default(),
                };
                statistics::match_history(executed, &rows)
            }
        }
    } else {
        let rows = match query_stats(
            client,
            running,
            &statistics::history_sql_with_capacity(executed.len()),
            deadline,
        )
        .await
        {
            Some(rows) => rows,
            None => query_stats(
                client,
                running,
                &statistics::history_sql(executed.len()),
                deadline,
            )
            .await
            .unwrap_or_default(),
        };
        statistics::match_history(executed, &rows)
    };
    let ids: Vec<String> = stats.iter().filter_map(|s| s.request_id.clone()).collect();
    if let Some(detail_sql) = statistics::detail_sql(&ids)
        && let Some(details) = query_stats(client, running, &detail_sql, deadline).await
    {
        statistics::attach_detail(&mut stats, &details);
    }
    stats
}

/// Try `LAST_USER_QUERY_ID()` then `PG_LAST_QUERY_ID()` for exact lookup of a
/// single statement in `sys_query_history`.
async fn exact_single_history(
    client: &RedshiftClient,
    running: &Running,
    deadline: Instant,
) -> Option<NamedRow> {
    let mut query_id = None;
    for id_sql in [
        statistics::last_user_query_id_sql(),
        statistics::pg_last_query_id_sql(),
    ] {
        if let Some(rows) = query_stats(client, running, id_sql, deadline).await
            && let Some(id) = statistics::parse_last_query_id(&rows)
        {
            query_id = Some(id);
            break;
        }
    }
    let id = query_id?;
    if let Some(sql) = statistics::history_by_id_sql_with_capacity(&id)
        && let Some(rows) = query_stats(client, running, &sql, deadline).await
    {
        return rows.into_iter().next();
    }
    let sql = statistics::history_by_id_sql(&id)?;
    query_stats(client, running, &sql, deadline)
        .await?
        .into_iter()
        .next()
}

/// Run one small statistics query within `deadline`; returns `None` when
/// cancelled, denied, or timed out.
async fn query_stats(
    client: &RedshiftClient,
    running: &Running,
    sql: &str,
    deadline: Instant,
) -> Option<Vec<NamedRow>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return None;
    }
    let read = tokio::select! {
        biased;
        _ = running.cancelled.cancelled() => return None,
        read = tokio::time::timeout(remaining, text_rows(client, sql)) => read,
    };
    match read {
        Ok(Ok(rows)) => Some(rows),
        Ok(Err(error)) => {
            tracing::debug!(%error, "redshift statistics query is not available");
            None
        }
        Err(_) => {
            tracing::debug!("redshift statistics query took too long");
            None
        }
    }
}

/// Every row of one small statement, by column name, as text.
async fn text_rows(client: &RedshiftClient, sql: &str) -> StudioResult<Vec<NamedRow>> {
    let in_flight = InFlight::new(client);
    let result = client.pg.client.simple_query(sql).await;
    // Any other error leaves the statement's fate and the session unknown.
    if result
        .as_ref()
        .err()
        .is_none_or(|e| e.as_db_error().is_some())
    {
        in_flight.finished();
    }
    let messages = result.map_err(|error| query_error(failure(error)))?;
    Ok(messages
        .iter()
        .filter_map(|message| match message {
            SimpleQueryMessage::Row(row) => Some(
                row.columns()
                    .iter()
                    .enumerate()
                    .map(|(i, column)| (column.name().to_string(), row.get(i).map(str::to_string)))
                    .collect(),
            ),
            _ => None,
        })
        .collect())
}

fn query_error(failure: Failure) -> StudioError {
    match failure {
        Failure::Server(error) => StudioError::QueryExecution(error.render(None)),
        Failure::Lost { detail, .. } => StudioError::QueryExecution(format!(
            "The connection to Amazon Redshift was lost: {detail}"
        )),
        Failure::Abandoned => StudioError::QueryCancelled,
        Failure::Studio(error) => error,
    }
}

/// Run a statement SQLly wrote itself, without a result or connection policy.
pub async fn execute_batch_on_client(client: &RedshiftClient, sql: &str) -> StudioResult<()> {
    crate::pg::execute_batch_on_client(&client.pg, sql).await
}

/// Run one small read and collect its result. For SQLly's own queries: it
/// applies no connection policy.
pub async fn query_rows_on_client(
    client: &RedshiftClient,
    sql: &str,
) -> StudioResult<MaterializedResultSet> {
    let in_flight = InFlight::new(client);
    let result = client.pg.client.simple_query(sql).await;
    // Any other error leaves the statement's fate and the session unknown.
    if result
        .as_ref()
        .err()
        .is_none_or(|e| e.as_db_error().is_some())
    {
        in_flight.finished();
    }
    let messages = result.map_err(|error| query_error(failure(error)))?;
    let mut columns = Vec::new();
    let mut kinds = Vec::new();
    let mut rows = Vec::new();
    for message in &messages {
        match message {
            SimpleQueryMessage::RowDescription(described) => {
                (columns, kinds) = described.iter().map(column).unzip();
                rows.clear();
            }
            SimpleQueryMessage::Row(row) => rows.push(cells(row, &kinds)),
            _ => {}
        }
    }
    Ok(MaterializedResultSet { columns, rows })
}

/// What a cancel request achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Nothing was running.
    Idle,
    /// The server ended the statement.
    ServerConfirmed { request_id: String },
    /// SQLly stopped reading, but the server did not end the statement in
    /// time, so it may still finish there.
    ClientOnly { request_id: String, reason: String },
}

impl CancelOutcome {
    /// The Messages-tab text for the outcome.
    pub fn message(&self) -> Option<String> {
        match self {
            CancelOutcome::Idle => None,
            CancelOutcome::ServerConfirmed { request_id } => Some(format!(
                "Cancelled: the statement running in session {request_id} has ended on the server."
            )),
            CancelOutcome::ClientOnly { request_id, reason } => Some(format!(
                "Stopped: SQLly stopped reading results, but the statement in session {request_id} may still be running on the server ({reason})."
            )),
        }
    }
}

/// Stops whatever a [`RedshiftClient`] is running.
pub struct RedshiftCancelHandle {
    run: Arc<RunState>,
    pg: PgCancelHandle,
    process_id: i32,
    profile: ConnectionProfile,
    credential_refresher: Option<CredentialRefresher>,
}

/// Obtain a cancel handle. It stays valid for every later run on the client.
pub fn cancel_handle(client: &RedshiftClient) -> RedshiftCancelHandle {
    RedshiftCancelHandle {
        run: client.run.clone(),
        pg: pg::cancel_handle(&client.pg),
        process_id: client.process_id(),
        profile: client.profile.clone(),
        credential_refresher: client.credential_refresher.clone(),
    }
}

impl RedshiftCancelHandle {
    /// Attach or override the async credential refresher used before opening a
    /// fallback `pg_cancel_backend` connection.
    pub fn with_credential_refresher(mut self, refresher: CredentialRefresher) -> Self {
        self.credential_refresher = Some(refresher);
        self
    }

    /// The session the running text streams into, for the cancel message.
    pub fn running_session(&self) -> Option<SessionId> {
        self.run
            .running
            .lock()
            .as_ref()
            .map(|running| running.session_id.clone())
    }

    /// Stop the run: no further statement starts from now on, the server gets
    /// a cancel request, and if that does not end the statement a second
    /// session calls `pg_cancel_backend`.
    pub fn cancel(self) -> impl Future<Output = CancelOutcome> + Send + 'static {
        let running = self.run.running.lock().clone();
        if let Some(running) = &running {
            running.cancelled.cancel();
        }
        async move {
            let Some(running) = running else {
                return CancelOutcome::Idle;
            };
            let request_id = self.process_id.to_string();
            let asked = tokio::time::timeout(CANCEL_WAIT, self.pg.cancel()).await;
            if matches!(asked, Ok(Ok(()))) && has_ended(&running).await {
                return CancelOutcome::ServerConfirmed { request_id };
            }
            let reason = match cancel_backend(
                &self.profile,
                self.process_id,
                self.credential_refresher.as_ref(),
            )
            .await
            {
                Ok(()) => {
                    if has_ended(&running).await {
                        return CancelOutcome::ServerConfirmed { request_id };
                    }
                    "it did not answer two cancel requests".to_string()
                }
                Err(error) => error.to_string(),
            };
            running.abandoned.cancel();
            CancelOutcome::ClientOnly { request_id, reason }
        }
    }
}

async fn has_ended(running: &Running) -> bool {
    tokio::time::timeout(CANCEL_WAIT, running.ended.cancelled())
        .await
        .is_ok()
}

/// Resolve the profile used for fallback `pg_cancel_backend`, invoking the
/// optional credential refresher first so expired temporary IAM passwords are
/// replaced before dialling.
async fn refreshed_cancel_profile(
    profile: &ConnectionProfile,
    refresher: Option<&CredentialRefresher>,
) -> StudioResult<ConnectionProfile> {
    let Some(refresh) = refresher else {
        return Ok(profile.clone());
    };
    match refresh(profile.clone()).await {
        Ok(fresh) => Ok(fresh),
        Err(error) => {
            if login_profile(profile).is_ok() {
                tracing::debug!(
                    %error,
                    "redshift cancel credential refresh failed; trying existing credentials"
                );
                Ok(profile.clone())
            } else {
                Err(error)
            }
        }
    }
}

/// Cancel from a second session, for servers whose load balancer does not
/// pass the protocol's own cancel request on.
async fn cancel_backend(
    profile: &ConnectionProfile,
    process_id: i32,
    refresher: Option<&CredentialRefresher>,
) -> StudioResult<()> {
    tokio::time::timeout(CANCEL_WAIT, async {
        let effective = refreshed_cancel_profile(profile, refresher).await?;
        let login = login_profile(&effective)?;
        let client = pg::open_client(&login).await.map_err(explain_sign_in)?;
        let sql = format!("SELECT pg_cancel_backend({process_id})");
        pg::execute_batch_on_client(&client, &sql).await
    })
    .await
    .unwrap_or_else(|_| {
        Err(StudioError::QueryExecution(
            "the second cancel request timed out".to_string(),
        ))
    })
}

/// Report a cancel outcome on the Messages tab of the session it stopped.
pub fn publish_cancel_outcome(
    events: &EventBus,
    session: Option<SessionId>,
    outcome: &CancelOutcome,
) {
    if let (Some(session_id), Some(text)) = (session, outcome.message()) {
        let _ = events.publish(EventPayload::Message { session_id, text });
    }
}

/// Databases the login can see, datashare databases included.
pub async fn list_databases_on_client(
    client: &RedshiftClient,
) -> StudioResult<Vec<DatabaseSummary>> {
    let text = redshift_sql(&MetadataQuery::Databases);
    let mut first_error = None;
    for unit in execution_units(&text, DatabaseType::Redshift) {
        match query_rows_on_client(client, &unit.text).await {
            Ok(result) => {
                return Ok(result
                    .rows
                    .into_iter()
                    .filter_map(|row| match row.into_iter().next() {
                        Some(CellValue::String(name)) => Some(DatabaseSummary {
                            name,
                            state: "ONLINE".to_string(),
                            compatibility_level: None,
                        }),
                        _ => None,
                    })
                    .collect());
            }
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error
        .unwrap_or_else(|| StudioError::QueryExecution("no database list was returned".into())))
}

/// `SqlTransport` for Amazon Redshift.
#[derive(Debug, Clone, Default)]
pub struct RedshiftTransport;

#[async_trait::async_trait]
impl SqlTransport for RedshiftTransport {
    /// Signing in proves the address, TLS and the credentials. No query is
    /// sent, because on Serverless every query is billed.
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        pg::open_client(&checked_login_profile(profile)?)
            .await
            .map_err(explain_sign_in)?;
        Ok(())
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        list_databases_on_client(&open_client(profile).await?).await
    }

    async fn execute_query(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        events: &EventBus,
        rows_tx: Option<&RowSender>,
    ) -> StudioResult<()> {
        let client = open_client(profile).await?;
        execute_on_client(&client, profile, sql, events, rows_tx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iam_profile(server: &str) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("rs", server, "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Redshift;
        profile.database = None;
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::RedshiftIam {
            profile: None,
            db_user: String::new(),
        });
        profile
    }

    #[test]
    fn the_temporary_password_signs_in_as_the_returned_user() {
        let mut profile = iam_profile("c.x.us-east-1.redshift.amazonaws.com");
        assert!(matches!(
            login_profile(&profile),
            Err(StudioError::AuthenticationMessage(_))
        ));
        profile.runtime_cloud_iam_token = Some("temporary".into());
        profile.runtime_database_user = Some("IAM:ann".into());
        let login = login_profile(&profile).unwrap();
        let AuthenticationType::SqlLogin {
            username,
            secret_ref,
        } = login.authentication
        else {
            panic!("expected a password login");
        };
        assert_eq!(username, "IAM:ann");
        assert_eq!(secret_ref.resolve().unwrap(), "temporary");
        assert_eq!(login.database.as_deref(), Some(DEFAULT_DATABASE));
    }

    #[tokio::test]
    async fn an_iam_password_is_not_sent_to_other_hosts() {
        for server in ["127.0.0.1", "redshift.amazonaws.com.evil.test"] {
            let mut profile = iam_profile(server);
            profile.runtime_cloud_iam_token = Some("temporary".into());
            profile.runtime_database_user = Some("IAM:ann".into());
            assert!(
                matches!(
                    open_client(&profile).await,
                    Err(StudioError::InvalidProfile(_))
                ),
                "{server}"
            );
        }
    }

    #[test]
    fn cancel_messages_say_what_happened() {
        assert_eq!(CancelOutcome::Idle.message(), None);
        let unsure = CancelOutcome::ClientOnly {
            request_id: "7".into(),
            reason: "timeout".into(),
        };
        assert!(unsure.message().unwrap().contains("may still be running"));
    }

    #[tokio::test]
    async fn cancel_refresher_replaces_expired_iam_credentials() {
        let mut stale = iam_profile("c.x.us-east-1.redshift.amazonaws.com");
        stale.runtime_cloud_iam_token = Some("expired-pw".into());
        stale.runtime_database_user = Some("IAM:ann".into());

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let refresher: CredentialRefresher = Arc::new(move |mut profile| {
            let seen = Arc::clone(&seen);
            Box::pin(async move {
                seen.fetch_add(1, Ordering::SeqCst);
                profile.runtime_cloud_iam_token = Some("fresh-pw".into());
                profile.runtime_database_user = Some("IAM:ann".into());
                Ok(profile)
            })
        });

        let updated = refreshed_cancel_profile(&stale, Some(&refresher))
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(updated.runtime_cloud_iam_token.as_deref(), Some("fresh-pw"));

        let failing: CredentialRefresher =
            Arc::new(|_| Box::pin(async { Err(StudioError::Authentication("sts down".into())) }));
        // With existing credentials, a refresh failure falls back to the existing profile.
        let fallback = refreshed_cancel_profile(&stale, Some(&failing))
            .await
            .unwrap();
        assert_eq!(
            fallback.runtime_cloud_iam_token.as_deref(),
            Some("expired-pw")
        );
        // Without existing credentials, the refresh error is surfaced directly.
        let empty = iam_profile("c.x.us-east-1.redshift.amazonaws.com");
        assert!(matches!(
            refreshed_cancel_profile(&empty, Some(&failing)).await,
            Err(StudioError::Authentication(_))
        ));
    }
}

//! # Snowflake driver
//!
//! Snowflake over its SQL REST API v2, in the other drivers' shape:
//! [`open_client_with`] / [`execute_on_client`] for the streaming query path,
//! [`query_rows_on_client`] for small reads, [`cancel_handle`] for Cancel and
//! [`SnowflakeTransport`] for the shared connection service.
//!
//! - [`request`], [`decode`], [`errors`], [`poll`] and [`session`] are pure:
//!   what is sent, what comes back, what it means, how long to wait, and what
//!   `USE` leaves behind.
//! - `wire` sends requests, follows a statement to its end and cancels it.
//! - `catalog` answers the explorer with `SHOW` commands, which need no
//!   warehouse and so never start billed compute.
//!
//! A submit carries a request id made before it is first sent. A lost answer
//! is asked for again with the same id, so a statement never runs twice; when
//! no answer comes at all, the run is reported as unknown.
//!
//! Every request is a session of its own. The statements of one run are sent
//! as one batch, so `SET`, `BEGIN` and temporary tables work within it, and
//! [`session`] carries `USE` from one run of a tab to the next.

#![forbid(unsafe_code)]

mod catalog;
pub mod decode;
pub mod errors;
pub mod poll;
pub mod request;
pub mod session;
mod wire;

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseSummary, DatabaseType, EventBus,
    EventPayload, MaterializedResultSet, ResultColumn, RowSender, ServerStatistics, SessionId,
    StudioError, StudioResult,
};
use sqlly_intel::metadata::snowflake_dialect::{CatalogRequest, snowflake_ident, snowflake_string};
use sqlly_lang::seclex::{ExecUnit, execution_units};
use tokio_util::sync::CancellationToken;

use crate::driver::QueryStreamer;
pub use crate::driver::{ConnectionService, SqlTransport};
use decode::{ColumnType, INCOMPLETE_RESULT, StatementReply};
use errors::SentText;
use request::{Context, Submission};
use session::{ContextChange, SessionKey};
pub use wire::{CancelOutcome, TokenSource};
use wire::{Job, Run, Wire};

/// Ceiling for a catalog read when the profile sets no statement timeout.
const DEFAULT_COLLECT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Added to the profile's timeout, so the server's own answer arrives first.
const COLLECT_TIMEOUT_GRACE: Duration = Duration::from_secs(30);

/// Number of remote result partitions downloaded concurrently in order.
const PARTITIONS_IN_FLIGHT: usize = 2;

struct Running {
    session_id: SessionId,
    run: Arc<Run>,
}

/// One tab's access to an account.
pub struct SnowflakeClient {
    wire: Arc<Wire>,
    /// The context the profile asks for, before any `USE`.
    origin: Context,
    context: Context,
    session: Option<SessionKey>,
    timeout: Option<Duration>,
    running: Arc<parking_lot::Mutex<Option<Running>>>,
    cancel: CancellationToken,
}

impl SnowflakeClient {
    /// The role, warehouse, database and schema the next run starts in.
    pub fn context(&self) -> &Context {
        &self.context
    }
}

/// The token a profile signs in with. Warehouse sign-ins are minted before
/// connecting; a pasted token is read from the credential store.
fn access_token(profile: &ConnectionProfile) -> StudioResult<String> {
    let token = match &profile.authentication {
        AuthenticationType::Warehouse(_) => profile.runtime_cloud_iam_token.clone(),
        AuthenticationType::AuthToken { secret_ref } => Some(secret_ref.resolve()?),
        _ => None,
    };
    token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            StudioError::Authentication(format!(
                "no Snowflake sign-in for {}: sign in for this connection, then connect again",
                profile.server
            ))
        })
}

pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<SnowflakeClient> {
    open_client_with(profile, None, None).await
}

/// Open a client. Nothing is sent until the first request.
///
/// `session` names the tab, so that `USE` carries over between its runs.
/// `source` replaces a token the server stops accepting mid-run.
pub async fn open_client_with(
    profile: &ConnectionProfile,
    session: Option<&str>,
    source: Option<Arc<dyn TokenSource>>,
) -> StudioResult<SnowflakeClient> {
    let host = request::account_host(&profile.server)?;
    let ready = sqlly_core::external_secret::ready(profile).await?;
    let profile = ready.as_ref();
    build_client(profile, format!("https://{host}"), false, session, source)
}

/// For tests: a client for a scripted server on this machine. The address is
/// fixed to loopback, so no setting can send a token to another plain-HTTP
/// host.
#[doc(hidden)]
pub fn open_loopback_client_for_tests(
    profile: &ConnectionProfile,
    port: u16,
    session: Option<&str>,
    source: Option<Arc<dyn TokenSource>>,
) -> StudioResult<SnowflakeClient> {
    let base_url = format!("http://127.0.0.1:{port}");
    build_client(profile, base_url, true, session, source)
}

fn build_client(
    profile: &ConnectionProfile,
    base_url: String,
    loopback: bool,
    session: Option<&str>,
    source: Option<Arc<dyn TokenSource>>,
) -> StudioResult<SnowflakeClient> {
    let token = access_token(profile)?;
    let http = wire::http_client(profile, &base_url, loopback)?;
    let origin = Context::from_profile(profile);
    let session = session.map(|tab| SessionKey::new(profile, tab));
    let context = match &session {
        Some(key) => session::recall(key, origin.clone()),
        None => origin.clone(),
    };
    Ok(SnowflakeClient {
        wire: Arc::new(Wire {
            http,
            base_url,
            profile: profile.clone(),
            token: parking_lot::Mutex::new(token),
            source,
            refreshing: tokio::sync::Mutex::new(()),
        }),
        origin,
        context,
        session,
        timeout: profile.statement_timeout(),
        running: Arc::new(parking_lot::Mutex::new(None)),
        cancel: CancellationToken::new(),
    })
}

/// Server-side cancellation handle for a [`SnowflakeClient`].
#[derive(Clone)]
pub struct SnowflakeCancelHandle {
    wire: Arc<Wire>,
    running: Arc<parking_lot::Mutex<Option<Running>>>,
    cancel: CancellationToken,
}

impl SnowflakeCancelHandle {
    /// The session the running request streams into, for the cancel message.
    pub fn running_session(&self) -> Option<SessionId> {
        self.running.lock().as_ref().map(|r| r.session_id.clone())
    }

    /// Cancel: the running request is captured and the driver released at
    /// once; the returned future asks the server to stop it.
    pub fn cancel(self) -> impl std::future::Future<Output = CancelOutcome> + Send + 'static {
        // Claimed before the driver is released, so its own clean-up leaves
        // the cancel, and the report about it, to this future.
        let run = self
            .running
            .lock()
            .as_ref()
            .map(|r| Arc::clone(&r.run))
            .filter(|run| run.claim());
        self.cancel.cancel();
        async move {
            match run {
                Some(run) => wire::stop_for_user(&self.wire, &run).await,
                None => CancelOutcome::Idle,
            }
        }
    }
}

pub fn cancel_handle(client: &SnowflakeClient) -> SnowflakeCancelHandle {
    SnowflakeCancelHandle {
        wire: Arc::clone(&client.wire),
        running: Arc::clone(&client.running),
        cancel: client.cancel.clone(),
    }
}

/// Publish a cancel outcome into the run's Messages.
pub fn publish_cancel_outcome(
    events: &EventBus,
    session: Option<SessionId>,
    outcome: &CancelOutcome,
) {
    if let (Some(session_id), Some(text)) = (session, outcome.message()) {
        let _ = events.publish(EventPayload::Message { session_id, text });
    }
}

/// How the statements of one run are sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// One request each. Needed for `->>`, which batches refuse, and used for
    /// `SHOW`, `DESCRIBE` and `USE`, since a batch always needs a warehouse.
    Separate,
    Batch,
}

fn plan(units: &[ExecUnit]) -> StudioResult<Plan> {
    if units.len() < 2 {
        return Ok(Plan::Separate);
    }
    // An unreadable `USE` would leave the following requests in the wrong
    // place; inside a batch the server keeps track.
    let carries = units
        .iter()
        .all(|u| session::context_change(&u.text) != Some(ContextChange::Unreadable));
    if units.iter().any(|u| u.text.contains("->>")) {
        if carries && !units.iter().any(|u| session::is_session_only(&u.text)) {
            return Ok(Plan::Separate);
        }
        return Err(StudioError::InvalidInput(
            "Snowflake does not accept the flow operator (->>) in a batch, so these statements would have to run in separate sessions, and some of them (SET, BEGIN, ALTER SESSION, USE with a computed name, temporary tables) depend on a shared one. Run the statement with ->> on its own.".to_string(),
        ));
    }
    let needs_no_warehouse = units.iter().all(|u| {
        matches!(
            session::lead_word(&u.text).as_str(),
            "SHOW" | "DESC" | "DESCRIBE" | "USE"
        )
    });
    Ok(if carries && needs_no_warehouse {
        Plan::Separate
    } else {
        Plan::Batch
    })
}

/// Run a script on an open client, streaming results through the shared
/// driver contract. The profile's safety policy is applied first, before
/// anything is sent.
pub async fn execute_on_client(
    client: &SnowflakeClient,
    profile: &ConnectionProfile,
    text: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    sqlly_intel::query::safety::apply_connection_policy_for(profile, text)?;
    if let Some(request) = CatalogRequest::parse(text) {
        let mut streamer = QueryStreamer::begin(events, rows_tx)?;
        let set = catalog::run(client, &request).await?;
        streamer.begin_result_set(set.columns).await?;
        for row in set.rows {
            if !streamer.push_row(row).await? {
                break;
            }
        }
        return streamer.finish().await;
    }
    let units = execution_units(text, DatabaseType::Snowflake);
    let plan = plan(&units)?;
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    let outcome = run_script(client, text, &units, plan, &mut streamer).await;
    *client.running.lock() = None;
    if let Err(error) = outcome {
        // Results of statements that did finish stay complete.
        streamer.close_result_set().await?;
        return Err(error);
    }
    streamer.finish().await
}

async fn run_script(
    client: &SnowflakeClient,
    source: &str,
    units: &[ExecUnit],
    plan: Plan,
    streamer: &mut QueryStreamer<'_>,
) -> StudioResult<()> {
    let started = Instant::now();
    let mut context = client.context.clone();
    let mut tally = Tally::default();
    let groups: Vec<&[ExecUnit]> = match plan {
        Plan::Separate => units.chunks(1).collect(),
        Plan::Batch => vec![units],
    };
    let mut outcome = Ok(());
    for group in groups {
        streamer.flush_now().await;
        outcome = run_group(client, source, group, &mut context, streamer, &mut tally).await;
        if outcome.is_err() || streamer.consumer_gone() {
            break;
        }
    }
    // Kept even when a later statement failed: the earlier `USE` took effect,
    // and the user sees the tab where it left it.
    if context != client.context {
        if let Some(key) = &client.session {
            session::remember(key, client.origin.clone(), context.clone());
        }
        if let Some(database) = &context.database
            && context.database != client.context.database
        {
            streamer.database_changed(database.clone())?;
        }
    }
    outcome?;
    if units.len() == 1 && session::is_session_only(&units[0].text) {
        streamer.message(
            "Every run is its own Snowflake session, so variables, session settings, temporary tables and an open transaction end with it. Run the statements that depend on this one together with it.",
        )?;
    }
    if !units.is_empty() {
        streamer.server_statistics(tally.into_statistics(started.elapsed()))?;
    }
    Ok(())
}

async fn run_group(
    client: &SnowflakeClient,
    source: &str,
    units: &[ExecUnit],
    context: &mut Context,
    streamer: &mut QueryStreamer<'_>,
    tally: &mut Tally,
) -> StudioResult<()> {
    let sent = SentText::join(units);
    let job = Job {
        submission: Submission::new(&sent.text, units.len(), context, client.timeout),
        source,
        sent: &sent,
        timeout: client.timeout,
    };
    let session_id = streamer.session_id().clone();
    let reply = wire::complete(&client.wire, &job, &client.cancel, |run| {
        *client.running.lock() = Some(Running { session_id, run });
    })
    .await?;
    if context.apply_all(units) {
        streamer.message(
            "SQLLY cannot tell where this USE or CREATE leads, so the next run starts where this one did. Choose the role, warehouse, database and schema by name to keep them.",
        )?;
    }
    if units.iter().any(|u| uses_warehouse(&u.text)) {
        tally.compute_name = context.warehouse.clone();
    }
    let request_id = reply.statement_handle.clone();
    match reply.statement_handles.as_deref() {
        Some(children) if units.len() > 1 && !children.is_empty() => {
            for handle in children {
                streamer.flush_now().await;
                let reply = wire::child(&client.wire, handle, &job, &client.cancel).await?;
                deliver(client, &job, reply, streamer, tally).await?;
                if streamer.consumer_gone() {
                    return Ok(());
                }
            }
        }
        _ => deliver(client, &job, reply, streamer, tally).await?,
    }
    // After the children, so the id of the whole batch is the one shown.
    if request_id.is_some() {
        tally.request_id = request_id;
    }
    Ok(())
}

/// Extract upper-cased keyword/identifier words from `text` (skipping leading
/// comments and non-word punctuation) for lightweight statement classification.
fn statement_words(text: &str, max: usize) -> Vec<String> {
    let mut words = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if words.len() >= max {
            break;
        }
        if c.is_whitespace() {
            continue;
        }
        if c == '-' && chars.peek() == Some(&'-') {
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(next) = chars.next() {
                if next == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        if c == '\'' {
            while let Some(next) = chars.next() {
                if next == '\\' {
                    chars.next();
                } else if next == '\'' {
                    if chars.peek() == Some(&'\'') {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '"' {
            while let Some(next) = chars.next() {
                if next == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            continue;
        }
        if c.is_alphabetic() || c == '_' {
            let mut word = String::from(c);
            while let Some(n) = chars.next_if(|n| n.is_alphanumeric() || matches!(n, '_' | '$')) {
                word.push(n);
            }
            words.push(word.to_uppercase());
        }
    }
    words
}

/// Statements that normally run on the virtual warehouse. Others are answered
/// by Snowflake's service layer.
fn uses_warehouse(text: &str) -> bool {
    let words = statement_words(text, 64);
    let Some(first) = words.first().map(String::as_str) else {
        return false;
    };
    match first {
        "SELECT" | "WITH" | "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY" | "CALL"
        | "EXPLAIN" | "VALUES" | "TABLE" | "BEGIN" => true,
        "EXECUTE" => words.get(1).map(String::as_str) == Some("IMMEDIATE"),
        "ALTER" => {
            words.get(1).map(String::as_str) == Some("TABLE")
                && words.iter().any(|w| w == "RECLUSTER")
        }
        "CREATE" => {
            let head = &words[1..words.len().min(7)];
            if head.iter().any(|w| w == "VIEW") {
                return true;
            }
            if head.iter().any(|w| w == "DYNAMIC") && head.iter().any(|w| w == "TABLE") {
                return true;
            }
            if let Some(table_pos) = head.iter().position(|w| w == "TABLE") {
                return words[table_pos + 2..].iter().any(|w| w == "AS");
            }
            false
        }
        _ => false,
    }
}

/// Stream one statement's result.
async fn deliver(
    client: &SnowflakeClient,
    job: &Job<'_>,
    reply: StatementReply,
    streamer: &mut QueryStreamer<'_>,
    tally: &mut Tally,
) -> StudioResult<()> {
    tally.add(&reply);
    if reply.code.as_deref() == Some(INCOMPLETE_RESULT) {
        streamer.message(format!(
            "Snowflake cut this result short: {}",
            reply.message.as_deref().unwrap_or("no reason given")
        ))?;
    }
    if reply.only_counts_rows()
        && let Some(changed) = reply.stats.as_ref().and_then(|s| s.rows_changed())
    {
        return streamer.statement_completed(changed);
    }
    if let Some(text) = reply.status_text() {
        streamer.message(text)?;
        return streamer.statement_completed(0);
    }
    if reply.columns().is_empty() {
        return streamer.statement_completed(0);
    }
    let columns = reply.columns().to_vec();
    streamer
        .begin_result_set(columns.iter().map(ColumnType::to_result_column).collect())
        .await?;
    let mut parts = Parts::new(&client.wire, job, &client.cancel, reply);
    while let Some(rows) = parts.next().await? {
        for row in rows {
            let cells = columns.iter().zip(&row).map(|(c, v)| c.decode(v)).collect();
            if !streamer.push_row(cells).await? {
                return Ok(());
            }
        }
        // The next part may take a while; what has arrived should be visible.
        streamer.flush_now().await;
    }
    Ok(())
}

/// The parts of one result, with remote partitions prefetched up to
/// [`PARTITIONS_IN_FLIGHT`] concurrently and yielded in order, each checked
/// against what the server said it holds so that a cut-off part cannot pass
/// for a short result.
struct Parts<'a> {
    width: usize,
    expected_total: u64,
    partition_row_counts: Vec<Option<u64>>,
    first: Option<Option<Vec<Vec<Value>>>>,
    stream: futures::stream::BoxStream<'a, StudioResult<(usize, Vec<Vec<Value>>)>>,
}

impl<'a> Parts<'a> {
    fn new(
        wire: &'a Wire,
        job: &'a Job<'a>,
        cancel: &'a CancellationToken,
        mut reply: StatementReply,
    ) -> Self {
        let width = reply.columns().len();
        let expected_total = reply
            .result_set_meta_data
            .as_ref()
            .and_then(|m| m.num_rows)
            .unwrap_or(0);
        let partition_row_counts: Vec<Option<u64>> =
            reply.partitions().iter().map(|p| p.row_count).collect();
        let partition_count = partition_row_counts.len();
        let handle = reply.statement_handle.clone();
        let first_data = reply.data.take();
        let stream = futures::stream::iter(1..partition_count)
            .map(move |index| {
                let handle = handle.clone();
                async move {
                    let Some(handle) = handle.as_deref() else {
                        return Err(errors::unreadable("the reply names no statement"));
                    };
                    let rows = wire::partition(wire, handle, index, job, cancel).await?;
                    Ok((index, rows))
                }
            })
            .buffered(PARTITIONS_IN_FLIGHT)
            .boxed();
        Self {
            width,
            expected_total,
            partition_row_counts,
            first: Some(first_data),
            stream,
        }
    }

    async fn next(&mut self) -> StudioResult<Option<Vec<Vec<Value>>>> {
        let (index, rows) = if let Some(first) = self.first.take() {
            if first.is_none() && self.expected_total > 0 {
                return Err(errors::unreadable("the rows are missing"));
            }
            (0, first.unwrap_or_default())
        } else {
            match self.stream.next().await {
                Some(Ok(pair)) => pair,
                Some(Err(err)) => return Err(err),
                None => return Ok(None),
            }
        };
        let stated = self.partition_row_counts.get(index).copied().flatten();
        if let Some(stated) = stated.filter(|n| *n != rows.len() as u64) {
            return Err(errors::unreadable(&format!(
                "part {} of the result holds {} rows instead of {stated}",
                index + 1,
                rows.len()
            )));
        }
        if rows.iter().any(|row| row.len() != self.width) {
            return Err(errors::unreadable(
                "a row does not have as many values as there are columns",
            ));
        }
        Ok(Some(rows))
    }
}

fn add(total: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *total = Some(total.unwrap_or(0).saturating_add(value));
    }
}

/// What the replies of one run report, summed. Snowflake's reply says nothing
/// about cost, cache or partitions scanned; those stay unreported.
#[derive(Default)]
struct Tally {
    request_id: Option<String>,
    compute_name: Option<String>,
    result_rows: Option<u64>,
    result_bytes: Option<u64>,
    rows_written: Option<u64>,
    raw: Vec<Value>,
}

impl Tally {
    fn add(&mut self, reply: &StatementReply) {
        let meta = reply.result_set_meta_data.as_ref();
        let written = reply.stats.as_ref().and_then(|s| s.rows_changed());
        add(&mut self.rows_written, written);
        if written.is_none() {
            add(&mut self.result_rows, meta.and_then(|m| m.num_rows));
            for part in reply.partitions() {
                add(&mut self.result_bytes, part.uncompressed_size);
            }
        }
        if reply.statement_handle.is_some() {
            self.request_id = reply.statement_handle.clone();
        }
        let stats = reply.stats.as_ref().map(|s| {
            json!({
                "numRowsInserted": s.num_rows_inserted,
                "numRowsUpdated": s.num_rows_updated,
                "numRowsDeleted": s.num_rows_deleted,
                "numDuplicateRowsUpdated": s.num_duplicate_rows_updated,
            })
        });
        let parts: Vec<Value> = reply
            .partitions()
            .iter()
            .map(|p| json!({ "rowCount": p.row_count, "uncompressedSize": p.uncompressed_size }))
            .collect();
        self.raw.push(json!({
            "statementHandle": reply.statement_handle,
            "createdOn": reply.created_on,
            "numRows": meta.and_then(|m| m.num_rows),
            "partitionInfo": parts,
            "stats": stats,
        }));
    }

    fn into_statistics(mut self, elapsed: Duration) -> ServerStatistics {
        let raw_json = match self.raw.len() {
            0 => String::new(),
            1 => self.raw.remove(0).to_string(),
            _ => Value::Array(self.raw).to_string(),
        };
        ServerStatistics {
            request_id: self.request_id,
            compute_name: self.compute_name,
            result_rows: self.result_rows,
            result_bytes: self.result_bytes,
            rows_written: self.rows_written,
            client_duration_ms: Some(elapsed.as_secs_f64() * 1000.0),
            raw_json,
            ..ServerStatistics::default()
        }
    }
}

/// One statement's whole result, undecoded.
pub(crate) struct Collected {
    pub columns: Vec<ColumnType>,
    pub rows: Vec<Vec<Value>>,
}

/// Run one statement and read its whole result. No safety policy: only for
/// text SQLLY wrote.
async fn collect(
    client: &SnowflakeClient,
    text: &str,
    context: &Context,
) -> StudioResult<Collected> {
    let unit = ExecUnit {
        text: text.to_string(),
        start: 0,
        end: text.len(),
        verbatim: true,
    };
    let sent = SentText::join(std::slice::from_ref(&unit));
    let job = Job {
        submission: Submission::new(text, 1, context, client.timeout),
        source: text,
        sent: &sent,
        timeout: client.timeout,
    };
    let deadline = client
        .timeout
        .map_or(DEFAULT_COLLECT_TIMEOUT, |t| t + COLLECT_TIMEOUT_GRACE);
    let work = async {
        let reply = wire::complete(&client.wire, &job, &client.cancel, |_| {}).await?;
        let columns = reply.columns().to_vec();
        let mut rows = Vec::new();
        let mut parts = Parts::new(&client.wire, &job, &client.cancel, reply);
        while let Some(part) = parts.next().await? {
            rows.extend(part);
        }
        Ok(Collected { columns, rows })
    };
    tokio::time::timeout(deadline, work)
        .await
        .unwrap_or(Err(StudioError::QueryTimeout(deadline)))
}

/// Materialized read of one statement or catalog request, with no safety
/// policy.
pub async fn query_rows_on_client(
    client: &SnowflakeClient,
    text: &str,
) -> StudioResult<MaterializedResultSet> {
    if let Some(request) = CatalogRequest::parse(text) {
        return catalog::run(client, &request).await;
    }
    let set = collect(client, text, &client.context).await?;
    let rows = set
        .rows
        .iter()
        .map(|row| {
            set.columns
                .iter()
                .zip(row)
                .map(|(c, v)| c.decode(v))
                .collect()
        })
        .collect();
    Ok(MaterializedResultSet {
        columns: set
            .columns
            .iter()
            .map(ColumnType::to_result_column)
            .collect(),
        rows,
    })
}

/// Sign in and check the role and warehouse, without starting the warehouse.
pub async fn test_on_client(client: &SnowflakeClient) -> StudioResult<()> {
    let context = client.context.without_warehouse();
    collect(client, "SHOW DATABASES LIMIT 1", &context).await?;
    let Some(warehouse) = &client.context.warehouse else {
        return Ok(());
    };
    if catalog::warehouse_is_visible(client, warehouse).await? {
        return Ok(());
    }
    let role = client.context.role.as_deref().unwrap_or("the default role");
    Err(StudioError::Connection(format!(
        "signed in, but {role} sees no warehouse named \"{warehouse}\". Names are case-sensitive here and are upper case unless they were created in quotes."
    )))
}

pub async fn list_databases_on_client(
    client: &SnowflakeClient,
) -> StudioResult<Vec<DatabaseSummary>> {
    let set = catalog::run(client, &CatalogRequest::Databases).await?;
    Ok(set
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
        .collect())
}

/// Summary of a Snowflake virtual warehouse from `SHOW WAREHOUSES`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnowflakeWarehouseInfo {
    pub name: String,
    pub state: String,
    pub size: String,
    pub auto_suspend: Option<u64>,
    pub running: u64,
    pub queued: u64,
}

/// Live control action for a Snowflake virtual warehouse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnowflakeWarehouseAction {
    Resume,
    Suspend,
    Resize(String),
}

fn collected_cell_text(columns: &[ColumnType], row: &[Value], name: &str) -> Option<String> {
    let at = columns.iter().position(|c| {
        c.name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    })?;
    let text = match columns[at].decode(row.get(at)?) {
        CellValue::String(text) => text,
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(n) => n.to_string(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::Null | CellValue::Bytes(_) => return None,
    };
    (!text.is_empty()).then_some(text)
}

fn collected_cell_u64(columns: &[ColumnType], row: &[Value], name: &str) -> Option<u64> {
    collected_cell_text(columns, row, name)?.parse().ok()
}

fn collected_cell_i64(columns: &[ColumnType], row: &[Value], name: &str) -> Option<i64> {
    collected_cell_text(columns, row, name)?.parse().ok()
}

fn collected_cell_json(columns: &[ColumnType], row: &[Value], name: &str) -> Value {
    let Some(at) = columns.iter().position(|c| {
        c.name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    }) else {
        return Value::Null;
    };
    let Some(raw) = row.get(at) else {
        return Value::Null;
    };
    match raw {
        Value::Null => Value::Null,
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        other => other.clone(),
    }
}

/// List virtual warehouses visible to the client without starting compute.
pub async fn list_warehouses_on_client(
    client: &SnowflakeClient,
) -> StudioResult<Vec<SnowflakeWarehouseInfo>> {
    let context = client.context.without_warehouse();
    let set = collect(client, "SHOW WAREHOUSES", &context).await?;
    Ok(set
        .rows
        .iter()
        .filter_map(|row| {
            let name = collected_cell_text(&set.columns, row, "name")?;
            Some(SnowflakeWarehouseInfo {
                name,
                state: collected_cell_text(&set.columns, row, "state").unwrap_or_default(),
                size: collected_cell_text(&set.columns, row, "size").unwrap_or_default(),
                auto_suspend: collected_cell_u64(&set.columns, row, "auto_suspend"),
                running: collected_cell_u64(&set.columns, row, "running").unwrap_or(0),
                queued: collected_cell_u64(&set.columns, row, "queued").unwrap_or(0),
            })
        })
        .collect())
}

/// List virtual warehouses visible to `profile` without starting compute.
pub async fn list_warehouses(
    profile: &ConnectionProfile,
) -> StudioResult<Vec<SnowflakeWarehouseInfo>> {
    let client = open_client(profile).await?;
    list_warehouses_on_client(&client).await
}

/// List roles visible to the client without starting compute.
pub async fn list_roles_on_client(client: &SnowflakeClient) -> StudioResult<Vec<String>> {
    let context = client.context.without_warehouse();
    let set = collect(client, "SHOW ROLES", &context).await?;
    Ok(set
        .rows
        .iter()
        .filter_map(|row| collected_cell_text(&set.columns, row, "name"))
        .collect())
}

/// List roles visible to `profile` without starting compute.
pub async fn list_roles(profile: &ConnectionProfile) -> StudioResult<Vec<String>> {
    let client = open_client(profile).await?;
    list_roles_on_client(&client).await
}

fn alter_warehouse_sql(
    warehouse_name: &str,
    action: &SnowflakeWarehouseAction,
) -> StudioResult<String> {
    if warehouse_name.trim().is_empty() {
        return Err(StudioError::InvalidInput(
            "Warehouse name must not be empty.".to_string(),
        ));
    }
    let ident = snowflake_ident(warehouse_name);
    match action {
        SnowflakeWarehouseAction::Resume => {
            Ok(format!("ALTER WAREHOUSE {ident} RESUME IF SUSPENDED"))
        }
        SnowflakeWarehouseAction::Suspend => Ok(format!("ALTER WAREHOUSE {ident} SUSPEND")),
        SnowflakeWarehouseAction::Resize(size) => {
            let trimmed = size.trim();
            if trimmed.is_empty()
                || !trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b' '))
            {
                return Err(StudioError::InvalidInput(format!(
                    "Invalid Snowflake warehouse size \"{size}\"."
                )));
            }
            Ok(format!(
                "ALTER WAREHOUSE {ident} SET WAREHOUSE_SIZE = {}",
                snowflake_string(trimmed)
            ))
        }
    }
}

/// Resume, suspend, or resize a Snowflake virtual warehouse.
pub async fn alter_warehouse_state_on_client(
    client: &SnowflakeClient,
    warehouse_name: &str,
    action: SnowflakeWarehouseAction,
) -> StudioResult<()> {
    let sql = alter_warehouse_sql(warehouse_name, &action)?;
    let context = client.context.without_warehouse();
    collect(client, &sql, &context).await?;
    Ok(())
}

/// Resume, suspend, or resize a Snowflake virtual warehouse for `profile`.
pub async fn alter_warehouse_state(
    profile: &ConnectionProfile,
    warehouse_name: &str,
    action: SnowflakeWarehouseAction,
) -> StudioResult<()> {
    let client = open_client(profile).await?;
    alter_warehouse_state_on_client(&client, warehouse_name, action).await
}

/// Summary metrics aggregated across a Snowflake query's operator profile.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SnowflakeQueryProfileSummary {
    pub partitions_scanned: Option<u64>,
    pub partitions_total: Option<u64>,
    pub bytes_scanned: Option<u64>,
    pub bytes_spilled_local: Option<u64>,
    pub bytes_spilled_remote: Option<u64>,
    /// Cache hit percentage in `0.0..=100.0`.
    pub cache_hit_pct: Option<f64>,
    pub execution_time_ms: Option<u64>,
    pub compilation_time_ms: Option<u64>,
    pub queued_time_ms: Option<u64>,
}

/// One operator node returned by `TABLE(GET_QUERY_OPERATOR_STATS(...))`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnowflakeQueryOperatorStat {
    pub step_id: Option<i64>,
    pub operator_id: Option<i64>,
    pub parent_operators: Vec<i64>,
    pub operator_type: String,
    pub input_rows: Option<u64>,
    pub output_rows: Option<u64>,
    pub bytes_scanned: Option<u64>,
    pub partitions_scanned: Option<u64>,
    pub partitions_total: Option<u64>,
    pub bytes_spilled_local: Option<u64>,
    pub bytes_spilled_remote: Option<u64>,
    pub cache_hit_pct: Option<f64>,
    pub overall_time_pct: Option<f64>,
    pub operator_statistics: Value,
    pub execution_time_breakdown: Value,
    pub operator_attributes: Value,
}

/// On-demand query profile from `TABLE(GET_QUERY_OPERATOR_STATS(<query_id>))`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnowflakeQueryProfile {
    pub query_id: String,
    pub operators: Vec<SnowflakeQueryOperatorStat>,
    pub summary: SnowflakeQueryProfileSummary,
}

fn validate_query_id(query_id: &str) -> StudioResult<&str> {
    let trimmed = query_id.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if valid {
        return Ok(trimmed);
    }
    Err(StudioError::InvalidInput(format!(
        "Invalid Snowflake query ID \"{query_id}\"."
    )))
}

fn json_u64(value: &Value, path: &[&str]) -> Option<u64> {
    let mut cur = value;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_u64()
        .or_else(|| cur.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| cur.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
        .or_else(|| cur.as_str().and_then(|s| s.parse().ok()))
}

fn json_f64(value: &Value, path: &[&str]) -> Option<f64> {
    let mut cur = value;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_f64()
        .or_else(|| cur.as_str().and_then(|s| s.parse().ok()))
}

fn normalize_pct(raw: f64) -> f64 {
    if raw <= 1.0 {
        (raw * 100.0).clamp(0.0, 100.0)
    } else {
        raw.clamp(0.0, 100.0)
    }
}

fn parse_parent_operators(value: &Value) -> Vec<i64> {
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn parse_query_profile(query_id: &str, set: &Collected) -> SnowflakeQueryProfile {
    let mut operators = Vec::with_capacity(set.rows.len());
    let mut summary = SnowflakeQueryProfileSummary::default();
    let mut weighted_cache_num = 0.0f64;
    let mut weighted_cache_den = 0.0f64;
    let mut unweighted_cache_sum = 0.0f64;
    let mut unweighted_cache_count = 0usize;

    for row in &set.rows {
        let stats = collected_cell_json(&set.columns, row, "operator_statistics");
        let breakdown = collected_cell_json(&set.columns, row, "execution_time_breakdown");
        let attributes = collected_cell_json(&set.columns, row, "operator_attributes");
        let parents =
            parse_parent_operators(&collected_cell_json(&set.columns, row, "parent_operators"));

        let input_rows = json_u64(&stats, &["input_rows"]);
        let output_rows = json_u64(&stats, &["output_rows"]);
        let bytes_scanned = json_u64(&stats, &["io", "bytes_scanned"]);
        let partitions_scanned = json_u64(&stats, &["pruning", "partitions_scanned"]);
        let partitions_total = json_u64(&stats, &["pruning", "partitions_total"]);
        let bytes_spilled_local = json_u64(&stats, &["spilling", "bytes_spilled_local_storage"]);
        let bytes_spilled_remote = json_u64(&stats, &["spilling", "bytes_spilled_remote_storage"]);
        let cache_hit_pct =
            json_f64(&stats, &["io", "percentage_scanned_from_cache"]).map(normalize_pct);
        let overall_time_pct = json_f64(&breakdown, &["overall_percentage"]).map(normalize_pct);

        add(&mut summary.partitions_scanned, partitions_scanned);
        add(&mut summary.partitions_total, partitions_total);
        add(&mut summary.bytes_scanned, bytes_scanned);
        add(&mut summary.bytes_spilled_local, bytes_spilled_local);
        add(&mut summary.bytes_spilled_remote, bytes_spilled_remote);

        if let Some(pct) = cache_hit_pct {
            unweighted_cache_sum += pct;
            unweighted_cache_count += 1;
            if let Some(bytes) = bytes_scanned.filter(|b| *b > 0) {
                weighted_cache_num += (bytes as f64) * pct;
                weighted_cache_den += bytes as f64;
            }
        }

        if summary.execution_time_ms.is_none() {
            summary.execution_time_ms = collected_cell_u64(&set.columns, row, "execution_time")
                .or_else(|| json_u64(&breakdown, &["execution_time_ms"]));
        }
        if summary.compilation_time_ms.is_none() {
            summary.compilation_time_ms = collected_cell_u64(&set.columns, row, "compilation_time")
                .or_else(|| json_u64(&breakdown, &["compilation_time_ms"]));
        }
        if summary.queued_time_ms.is_none() {
            let mut queued: Option<u64> = None;
            for col in [
                "queued_time",
                "queued_overload_time",
                "queued_provisioning_time",
                "queued_repair_time",
            ] {
                add(&mut queued, collected_cell_u64(&set.columns, row, col));
            }
            summary.queued_time_ms = queued.or_else(|| json_u64(&breakdown, &["queued_time_ms"]));
        }

        operators.push(SnowflakeQueryOperatorStat {
            step_id: collected_cell_i64(&set.columns, row, "step_id"),
            operator_id: collected_cell_i64(&set.columns, row, "operator_id"),
            parent_operators: parents,
            operator_type: collected_cell_text(&set.columns, row, "operator_type")
                .unwrap_or_default(),
            input_rows,
            output_rows,
            bytes_scanned,
            partitions_scanned,
            partitions_total,
            bytes_spilled_local,
            bytes_spilled_remote,
            cache_hit_pct,
            overall_time_pct,
            operator_statistics: stats,
            execution_time_breakdown: breakdown,
            operator_attributes: attributes,
        });
    }

    if weighted_cache_den > 0.0 {
        summary.cache_hit_pct = Some(weighted_cache_num / weighted_cache_den);
    } else if unweighted_cache_count > 0 {
        summary.cache_hit_pct = Some(unweighted_cache_sum / unweighted_cache_count as f64);
    }

    SnowflakeQueryProfile {
        query_id: query_id.to_string(),
        operators,
        summary,
    }
}

/// Load operator-level query profile stats for `query_id` on an open client.
pub async fn fetch_query_profile_on_client(
    client: &SnowflakeClient,
    query_id: &str,
) -> StudioResult<SnowflakeQueryProfile> {
    let query_id = validate_query_id(query_id)?;
    let sql = format!(
        "SELECT * FROM TABLE(GET_QUERY_OPERATOR_STATS({}))",
        snowflake_string(query_id)
    );
    let set = collect(client, &sql, &client.context).await?;
    Ok(parse_query_profile(query_id, &set))
}

/// Load operator-level query profile stats for `query_id` using `profile`.
pub async fn fetch_query_profile(
    profile: &ConnectionProfile,
    query_id: &str,
) -> StudioResult<SnowflakeQueryProfile> {
    let client = open_client(profile).await?;
    fetch_query_profile_on_client(&client, query_id).await
}

/// `SqlTransport` for the shared [`ConnectionService`].
#[derive(Debug, Clone, Default)]
pub struct SnowflakeTransport;

#[async_trait::async_trait]
impl SqlTransport for SnowflakeTransport {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let client = open_client(profile).await?;
        let timeout = profile.timeout();
        tokio::time::timeout(timeout, test_on_client(&client))
            .await
            .unwrap_or_else(|_| {
                Err(StudioError::Connection(format!(
                    "timed out connecting to {} after {timeout:?}",
                    profile.server
                )))
            })
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let client = open_client(profile).await?;
        list_databases_on_client(&client).await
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

fn result_column(name: &str) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: "VARCHAR".to_string(),
        nullable: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(texts: &[&str]) -> Vec<ExecUnit> {
        texts
            .iter()
            .map(|text| ExecUnit {
                text: text.to_string(),
                start: 0,
                end: text.len(),
                verbatim: true,
            })
            .collect()
    }

    #[test]
    fn statements_share_a_session_unless_they_need_no_warehouse() {
        for (texts, expected) in [
            (&["SELECT 1"][..], Plan::Separate),
            (&["SELECT 1", "SELECT 2"][..], Plan::Batch),
            (&["USE ROLE r", "SHOW TABLES"][..], Plan::Separate),
            (&["USE ROLE IDENTIFIER($r)", "SHOW TABLES"][..], Plan::Batch),
            (&["USE ROLE r", "SELECT 1"][..], Plan::Batch),
            (
                &["SHOW TABLES ->> SELECT * FROM $1", "SELECT 1"][..],
                Plan::Separate,
            ),
        ] {
            assert_eq!(plan(&units(texts)).unwrap(), expected, "{texts:?}");
        }
        for texts in [
            ["SET a = 1", "SHOW TABLES ->> SELECT $a"],
            ["USE ROLE IDENTIFIER('r')", "SHOW TABLES ->> SELECT 1"],
        ] {
            assert!(plan(&units(&texts)).is_err(), "{texts:?}");
        }
    }

    #[test]
    fn unreported_statistics_stay_unknown() {
        let mut tally = Tally::default();
        tally.add(&StatementReply::default());
        let stats = tally.into_statistics(Duration::from_millis(5));
        assert_eq!(stats.result_rows, None);
        assert_eq!(stats.rows_written, None);
        assert_eq!(stats.cache_hit, None);
        assert_eq!(stats.bytes_billed, None);
        assert_eq!(stats.request_id, None);
    }

    #[test]
    fn warehouse_heuristic_covers_compute_statements() {
        for sql in [
            "SELECT 1",
            "-- leading comment\nSELECT 1",
            "WITH cte AS (SELECT 1) SELECT * FROM cte",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE",
            "COPY INTO t FROM @stage",
            "CALL my_proc()",
            "CREATE TABLE t AS SELECT 1",
            "CREATE OR REPLACE TRANSIENT TABLE db.s.t AS SELECT * FROM src",
            "CREATE VIEW v AS SELECT 1",
            "CREATE OR REPLACE SECURE MATERIALIZED VIEW mv AS SELECT 1",
            "CREATE DYNAMIC TABLE dt TARGET_LAG = '1 minute' WAREHOUSE = wh AS SELECT 1",
            "ALTER TABLE db.s.t RECLUSTER",
            "EXPLAIN SELECT * FROM t",
            "VALUES (1, 'a'), (2, 'b')",
            "TABLE my_table",
            "EXECUTE IMMEDIATE $$BEGIN RETURN 1; END;$$",
            "BEGIN SELECT 1; END;",
        ] {
            assert!(
                uses_warehouse(sql),
                "expected uses_warehouse=true for: {sql}"
            );
        }
        for sql in [
            "SHOW TABLES",
            "DESCRIBE TABLE t",
            "USE ROLE analyst",
            "CREATE TABLE t (a INT, b VARCHAR)",
            "DROP TABLE t",
            "ALTER TABLE t ADD COLUMN c INT",
            "GRANT SELECT ON TABLE t TO ROLE r",
        ] {
            assert!(
                !uses_warehouse(sql),
                "expected uses_warehouse=false for: {sql}"
            );
        }
    }

    #[test]
    fn alter_warehouse_sql_quotes_identifiers_and_validates_size() {
        assert_eq!(
            alter_warehouse_sql("my \"wh\"", &SnowflakeWarehouseAction::Resume).unwrap(),
            "ALTER WAREHOUSE \"my \"\"wh\"\"\" RESUME IF SUSPENDED"
        );
        assert_eq!(
            alter_warehouse_sql("COMPUTE_WH", &SnowflakeWarehouseAction::Suspend).unwrap(),
            "ALTER WAREHOUSE \"COMPUTE_WH\" SUSPEND"
        );
        assert_eq!(
            alter_warehouse_sql(
                "COMPUTE_WH",
                &SnowflakeWarehouseAction::Resize("2X-LARGE".into())
            )
            .unwrap(),
            "ALTER WAREHOUSE \"COMPUTE_WH\" SET WAREHOUSE_SIZE = '2X-LARGE'"
        );
        assert!(alter_warehouse_sql("  ", &SnowflakeWarehouseAction::Resume).is_err());
        assert!(
            alter_warehouse_sql(
                "WH",
                &SnowflakeWarehouseAction::Resize("LARGE; DROP TABLE x".into())
            )
            .is_err()
        );
    }

    #[test]
    fn query_id_validation_rejects_injection() {
        assert_eq!(
            validate_query_id("01b2c3d4-0506-7890-abcd-ef1234567890").unwrap(),
            "01b2c3d4-0506-7890-abcd-ef1234567890"
        );
        for bad in ["", "   ", "abc'; DROP TABLE t;--", "a/b", "a b"] {
            assert!(validate_query_id(bad).is_err(), "{bad}");
        }
    }
}

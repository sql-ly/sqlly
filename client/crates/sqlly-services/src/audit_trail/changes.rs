//! Changes on record before they are sent, whoever sends them.
//!
//! [`recorded`] wraps the two services every dialog gets its changes through,
//! so one that was written without a thought for the log is covered too. On a
//! connection whose statements are recorded, whatever is not certainly a read
//! gets an entry first, and one that cannot get an entry is not sent. Only
//! statements that end or undo something always go out: refusing them would
//! leave locks and transactions behind.
//!
//! A change that failed, was cancelled or ended unseen gets a second entry, so
//! one that stands alone was carried out as far as SQLLY could see.
//!
//! A caller that puts its statement on record itself, with how it ended,
//! takes the executor below: [`crate::query::recorded_by_caller`].

use std::sync::Arc;

use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType, DisplayMessage, StudioError, StudioResult};

use super::rules::Rules;
use super::{AuditAction, AuditEntry, AuditError};
use crate::query::{
    ManualTxNotes, ManualTxState, QueryEvent, QueryExecutor, QueryHandle, RunFailure,
    ScriptTransactionState, TransactionEnd, TransactionEnded,
};
use crate::row_editing::{
    BatchOutcome, BatchRequest, DeleteRowOutcome, DeleteRowRequest, FkLabelRequest, FkLabelResult,
    FkSearchRequest, FkSearchResult, InsertRowOutcome, InsertRowRequest, RelatedRowsRequest,
    RelatedRowsResult, RowEditOpenOutcome, RowEditOpenRequest, RowEditingService, StagedOp,
    TableTarget, UpdateRowOutcome, UpdateRowRequest,
};
use crate::services::Services;

/// Whether a connection counts as production now.
pub type IsProduction = Arc<dyn Fn(&ConnectionProfile) -> bool + Send + Sync>;

type Write = Arc<dyn Fn(AuditEntry) -> Result<(), AuditError> + Send + Sync>;

const SENT: &str = "change sent";
const FAILED: &str = "change failed";
const CANCELLED: &str = "change cancelled";
const UNSEEN: &str = "change ended, outcome not known";
const NOTHING: &str = "nothing changed";

/// Errors that say themselves that nobody knows the outcome.
const NOT_KNOWN: [&str; 5] = [
    "services.query.errors.commit_unknown",
    "services.query.errors.change_unknown",
    "services.query.errors.change_unknown_after_error",
    "services.query.errors.commit_not_confirmed",
    "services.query.errors.commit_rest_rolled_back",
];

const NOT_RUN: &str = "workbench.audit_trail.not_run";

/// `services` with every change put on record before it is sent. Unchanged in
/// a release without the audit trail.
#[must_use]
pub fn recorded(services: Services, is_production: IsProduction) -> Services {
    if !super::is_on() || services.queries.recorded_by_caller().is_some() {
        return services;
    }
    let gate = Gate {
        is_production,
        write: Arc::new(super::record),
    };
    gate.around(services)
}

/// Put a change on record that does not go through [`Services`], such as one
/// made by a tool of its own. `subject` names what and where, never a value.
/// `Err` means it must not be made.
pub async fn admit(
    profile: &ConnectionProfile,
    production: bool,
    sql: Option<&str>,
    subject: &str,
) -> Result<(), DisplayMessage> {
    match gate_for(profile, production) {
        Some(gate) => gate.put(entry_for(profile, sql, subject)).await,
        None => Ok(()),
    }
}

/// Put on record how a change [`admit`] let through ended. `subject` says it.
pub async fn ended(
    profile: &ConnectionProfile,
    production: bool,
    sql: Option<&str>,
    subject: &str,
) {
    if let Some(gate) = gate_for(profile, production) {
        gate.put_end(entry_for(profile, sql, subject)).await;
    }
}

/// Whether `error` says that a change was not sent because it could not be put
/// on record.
#[must_use]
pub fn is_not_recorded(error: &StudioError) -> bool {
    matches!(error, StudioError::Message(message) if message.key() == Some(NOT_RUN))
}

/// The gate for `profile`, if its changes go on record.
fn gate_for(profile: &ConnectionProfile, production: bool) -> Option<Gate> {
    if !super::is_on() {
        return None;
    }
    let gate = Gate {
        is_production: Arc::new(move |_: &ConnectionProfile| production),
        write: Arc::new(super::record),
    };
    gate.covers(profile).then_some(gate)
}

fn entry_for(profile: &ConnectionProfile, sql: Option<&str>, subject: &str) -> AuditEntry {
    let mut entry = AuditEntry::new(AuditAction::Query).on(profile);
    if let Some(sql) = sql {
        entry = entry.sql(sql, profile.database_type);
    }
    entry.subject(subject)
}

#[derive(Clone)]
struct Gate {
    is_production: IsProduction,
    write: Write,
}

impl Gate {
    fn around(self, mut services: Services) -> Services {
        services.queries = Arc::new(RecordedQueries {
            inner: services.queries,
            gate: self.clone(),
        });
        services.row_editing = Arc::new(RecordedRows {
            inner: services.row_editing,
            gate: self,
        });
        services
    }

    fn covers(&self, profile: &ConnectionProfile) -> bool {
        (self.is_production)(profile) || Rules::load().records_statements(false)
    }

    /// Write `entry` and wait for it.
    async fn put(&self, entry: AuditEntry) -> Result<(), DisplayMessage> {
        let write = Arc::clone(&self.write);
        off_thread(move || write(entry).map_err(|e| e.to_string()))
            .await
            .map_err(|error| refusal(&error))
    }

    /// Write how a change ended. That it cannot be written changes nothing.
    async fn put_end(&self, entry: AuditEntry) {
        if let Err(error) = self.put(entry).await {
            tracing::error!(%error, "the end of a change is missing from the audit log");
        }
    }

    /// Write `entry` if that is possible, without holding anything up.
    fn note(&self, entry: AuditEntry) -> Option<tokio::task::JoinHandle<()>> {
        let write = Arc::clone(&self.write);
        let work = move || {
            if let Err(error) = write(entry) {
                tracing::error!(%error, "the end of a change is missing from the audit log");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => Some(runtime.spawn_blocking(work)),
            Err(_) => {
                std::thread::spawn(work);
                None
            }
        }
    }

    /// Before `sql` is sent to `profile`. Returns whether its end matters.
    async fn admit_sql(&self, profile: &ConnectionProfile, sql: &str) -> StudioResult<bool> {
        if !self.covers(profile) {
            return Ok(false);
        }
        let engine = profile.database_type;
        if only_ends(engine, sql) {
            self.note(sent(profile, sql));
            return Ok(false);
        }
        let (write, profile, sql) = (Arc::clone(&self.write), profile.clone(), sql.to_string());
        off_thread(move || {
            if sqlly_intel::query::safety::classify_select_only_for(engine, &sql).select_only {
                return Ok(false);
            }
            let written = write(sent(&profile, &sql)).map_err(|e| e.to_string());
            written.map(|()| true)
        })
        .await
        .map_err(|error| StudioError::Message(refusal(&error)))
    }

    /// Put `sql` on record, send it by `run`, and put a bad end on record.
    async fn send(
        &self,
        queries: &Arc<dyn QueryExecutor>,
        profile: &ConnectionProfile,
        sql: &str,
        run: impl Future<Output = StudioResult<QueryHandle>> + Send,
    ) -> StudioResult<QueryHandle> {
        if !self.admit_sql(profile, sql).await? {
            return run.await;
        }
        let entry = sent(profile, sql);
        match run.await {
            Ok(handle) => Ok(self.follow(Arc::clone(queries), handle, entry)),
            Err(error) => {
                let how = how_it_failed(&error, profile.database_type);
                self.put_end(entry.subject(how)).await;
                Err(error)
            }
        }
    }

    /// `handle`, with a bad end of the change `entry` tells of on record
    /// before whoever reads the events learns of it.
    fn follow(
        &self,
        queries: Arc<dyn QueryExecutor>,
        handle: QueryHandle,
        entry: AuditEntry,
    ) -> QueryHandle {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return handle;
        };
        let QueryHandle {
            task_id,
            mut events,
        } = handle;
        let (tx, rx) = tokio::sync::mpsc::channel(events.max_capacity());
        let gate = self.clone();
        let task = task_id.clone();
        runtime.spawn(async move {
            // Taken when the end is known.
            let mut entry = Some(entry);
            loop {
                let event = tokio::select! {
                    biased;
                    event = events.recv() => event,
                    () = tx.closed() => None,
                };
                let Some(event) = event else { break };
                let bad = match &event {
                    QueryEvent::Completed { .. } => {
                        entry = None;
                        None
                    }
                    QueryEvent::Error { .. } => Some(match queries.run_failure(&task) {
                        Some(RunFailure::Answered | RunFailure::NotSent) => FAILED,
                        Some(RunFailure::Unknown) | None => UNSEEN,
                    }),
                    QueryEvent::Cancelled => Some(CANCELLED),
                    _ => None,
                };
                if let Some(how) = bad
                    && let Some(entry) = entry.take()
                {
                    gate.put_end(entry.subject(how)).await;
                }
                if tx.send(event).await.is_err() {
                    break;
                }
            }
            if let Some(entry) = entry {
                gate.put_end(entry.subject(UNSEEN)).await;
            }
        });
        QueryHandle {
            task_id,
            events: rx,
        }
    }

    /// Before `rows` rows of `target` are changed by `what`. Returns the
    /// change as [`Self::rows_ended`] takes it.
    async fn admit_rows(
        &self,
        profile: &ConnectionProfile,
        target: Option<&TableTarget>,
        what: &str,
        rows: usize,
    ) -> StudioResult<Option<RowsSent>> {
        if !self.covers(profile) {
            return Ok(None);
        }
        let table = target.map_or_else(
            || "unknown table".to_string(),
            |target| target.quoted_for(profile.database_type),
        );
        let entry = AuditEntry::new(AuditAction::Query)
            .on(profile)
            .rows(rows as u64);
        let place = format!("{table}: {what}");
        self.put(entry.clone().subject(format!("{SENT} to {place}")))
            .await
            .map_err(StudioError::Message)?;
        let engine = profile.database_type;
        Ok(Some(RowsSent {
            entry,
            place,
            engine,
        }))
    }

    /// Put on record that the change of `sent` failed, or changed nothing.
    async fn rows_ended<T>(
        &self,
        sent: Option<RowsSent>,
        result: StudioResult<T>,
        changed: impl Fn(&T) -> bool,
    ) -> StudioResult<T> {
        let how = match &result {
            Ok(outcome) if changed(outcome) => return result,
            Ok(_) => NOTHING,
            Err(error) => match &sent {
                Some(sent) => how_it_failed(error, sent.engine),
                None => return result,
            },
        };
        if let Some(RowsSent { entry, place, .. }) = sent {
            self.put_end(entry.subject(format!("{how} in {place}")))
                .await;
        }
        result
    }
}

/// A change of rows that is on record.
struct RowsSent {
    entry: AuditEntry,
    place: String,
    engine: DatabaseType,
}

/// `FAILED` only when it is certain that nothing was changed.
fn how_it_failed(error: &StudioError, engine: DatabaseType) -> &'static str {
    match error {
        StudioError::Connection(_) | StudioError::QueryTimeout(_) | StudioError::QueryCancelled => {
            UNSEEN
        }
        StudioError::QueryExecution(_) => match RunFailure::of(error, engine.connection_kind()) {
            RunFailure::Unknown => UNSEEN,
            RunFailure::Answered | RunFailure::NotSent => FAILED,
        },
        StudioError::QueryExecutionMessage(message)
            if message.key().is_some_and(|key| NOT_KNOWN.contains(&key)) =>
        {
            UNSEEN
        }
        _ => FAILED,
    }
}

/// As [`how_it_failed`], for a COMMIT or ROLLBACK.
fn how_an_end_failed(error: &StudioError, engine: DatabaseType) -> &'static str {
    if error.message().key() == Some("services.query.errors.transaction_unsure") {
        return UNSEEN;
    }
    how_it_failed(error, engine)
}

fn sent(profile: &ConnectionProfile, sql: &str) -> AuditEntry {
    AuditEntry::new(AuditAction::Query)
        .on(profile)
        .sql(sql, profile.database_type)
        .subject(SENT)
}

fn refusal(error: &str) -> DisplayMessage {
    DisplayMessage::new(
        NOT_RUN,
        format!("Not run, because this statement could not be added to the audit log: {error}"),
    )
    .with_arg("error", error)
}

/// Run `work` where it may block.
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => runtime
            .spawn_blocking(work)
            .await
            .unwrap_or_else(|e| Err(e.to_string())),
        Err(_) => work(),
    }
}

/// Whether `sql` does nothing but undo, or end something that was begun.
/// Anything not written exactly so counts as a change.
fn only_ends(engine: DatabaseType, sql: &str) -> bool {
    const LONGEST: usize = 1024;
    if sql.len() > LONGEST {
        return false;
    }
    if engine.is_command_engine() {
        return sql.trim().eq_ignore_ascii_case("DISCARD");
    }
    let mut parts = sql
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .peekable();
    (parts.peek().is_some() && parts.all(is_end)) || drops_profiler_session(sql)
}

fn is_end(statement: &str) -> bool {
    let upper = statement.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    match words.as_slice() {
        ["REVERT" | "ABORT"]
        | ["UNLOCK", "TABLES"]
        | ["RESET", "ROLE"]
        | ["RESET", "SESSION", "AUTHORIZATION"]
        | [
            "SET",
            "SHOWPLAN_XML" | "SHOWPLAN_ALL" | "SHOWPLAN_TEXT" | "NOEXEC" | "PARSEONLY" | "FMTONLY",
            "OFF",
        ]
        | [
            "SET",
            "STATISTICS",
            "XML" | "PROFILE" | "IO" | "TIME",
            "OFF",
        ] => true,
        ["SET", "IDENTITY_INSERT", table, "OFF"] => is_name(table),
        ["IF", "@@TRANCOUNT", ">", "0", rest @ ..] => is_rollback(rest),
        rest => is_rollback(rest),
    }
}

fn is_rollback(words: &[&str]) -> bool {
    let ["ROLLBACK", rest @ ..] = words else {
        return false;
    };
    let (named, rest) = match rest {
        ["TRAN" | "TRANSACTION", rest @ ..] => (true, rest),
        ["WORK", rest @ ..] => (false, rest),
        rest => (false, rest),
    };
    match rest {
        [] => true,
        [name] => named && is_name(name),
        ["TO", name] | ["TO", "SAVEPOINT", name] => is_name(name),
        _ => false,
    }
}

fn is_name(word: &str) -> bool {
    word.chars().all(|c| {
        c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$' | '.' | '[' | ']' | '"' | '`')
    })
}

/// The query profiler removing its own session from the server.
fn drops_profiler_session(sql: &str) -> bool {
    use crate::admin::query_profiler::{PROFILER_SESSION_PREFIX, ProfilerScope, drop_session_sql};
    let Some((name, _)) = sql
        .split_once("DROP EVENT SESSION [")
        .and_then(|(_, rest)| rest.split_once(']'))
    else {
        return false;
    };
    name.starts_with(PROFILER_SESSION_PREFIX)
        && [ProfilerScope::Server, ProfilerScope::Database]
            .into_iter()
            .any(|scope| drop_session_sql(scope, name) == sql)
}

struct RecordedQueries {
    inner: Arc<dyn QueryExecutor>,
    gate: Gate,
}

#[async_trait]
impl QueryExecutor for RecordedQueries {
    fn recorded_by_caller(&self) -> Option<Arc<dyn QueryExecutor>> {
        Some(Arc::clone(&self.inner))
    }

    fn run_failure(&self, task_id: &str) -> Option<RunFailure> {
        self.inner.run_failure(task_id)
    }

    fn leaves_transaction_open(&self, profile: &ConnectionProfile, session: &str) -> bool {
        self.inner.leaves_transaction_open(profile, session)
    }

    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let run = self.inner.execute(profile, sql, row_buffer);
        self.gate.send(&self.inner, profile, sql, run).await
    }

    async fn execute_in_session(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let run = self
            .inner
            .execute_in_session(profile, session, sql, row_buffer);
        self.gate.send(&self.inner, profile, sql, run).await
    }

    async fn execute_full_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let run = self
            .inner
            .execute_full_values(profile, session, sql, row_buffer);
        self.gate.send(&self.inner, profile, sql, run).await
    }

    async fn execute_exact_values(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let run = self
            .inner
            .execute_exact_values(profile, session, sql, row_buffer);
        self.gate.send(&self.inner, profile, sql, run).await
    }

    async fn execute_for_grid(
        &self,
        profile: &ConnectionProfile,
        session: Option<&str>,
        sql: &str,
        row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let run = self
            .inner
            .execute_for_grid(profile, session, sql, row_buffer);
        self.gate.send(&self.inner, profile, sql, run).await
    }

    fn evict_profile(&self, profile: &ConnectionProfile) {
        self.inner.evict_profile(profile);
    }

    fn evict_idle_connections(&self, profile: &ConnectionProfile) {
        self.inner.evict_idle_connections(profile);
    }

    fn close_sessions(&self, prefix: &str) {
        self.inner.close_sessions(prefix);
    }

    fn closable_session(&self, name: &str) -> String {
        self.inner.closable_session(name)
    }

    async fn begin_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> StudioResult<ManualTxState> {
        self.inner.begin_manual_transaction(profile, session).await
    }

    /// A COMMIT without an entry is refused, and the transaction stays open.
    async fn end_manual_transaction(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        end: TransactionEnd,
    ) -> StudioResult<TransactionEnded> {
        let covered = self.gate.covers(profile);
        let commits = covered && matches!(&end, TransactionEnd::Commit);
        let mut noted = None;
        if covered {
            match &end {
                TransactionEnd::Commit => self
                    .gate
                    .put(sent(profile, "COMMIT"))
                    .await
                    .map_err(StudioError::Message)?,
                TransactionEnd::Rollback => noted = self.gate.note(sent(profile, "ROLLBACK")),
            }
        }
        let ended = self
            .inner
            .end_manual_transaction(profile, session, end)
            .await;
        if covered && let Err(error) = &ended {
            // The ROLLBACK itself comes first in the log.
            if let Some(noted) = noted {
                let _ = noted.await;
            }
            let what = if commits { "COMMIT" } else { "ROLLBACK" };
            let how = how_an_end_failed(error, profile.database_type);
            self.gate.put_end(sent(profile, what).subject(how)).await;
        }
        ended
    }

    fn abandon_manual_transaction(&self, profile: &ConnectionProfile, session: &str) {
        self.inner.abandon_manual_transaction(profile, session);
        if self.gate.covers(profile) {
            self.gate.note(sent(profile, "ROLLBACK"));
        }
    }

    fn manual_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> Option<ManualTxState> {
        self.inner.manual_transaction_state(profile, session)
    }

    fn manual_transaction_notes(
        &self,
        profile: &ConnectionProfile,
        session: &str,
    ) -> ManualTxNotes {
        self.inner.manual_transaction_notes(profile, session)
    }

    async fn open_script_session(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        begin: bool,
    ) -> StudioResult<bool> {
        self.inner
            .open_script_session(profile, session, begin)
            .await
    }

    fn script_session_lost(&self, profile: &ConnectionProfile, session: &str) -> bool {
        self.inner.script_session_lost(profile, session)
    }

    fn script_session_let_go(&self, profile: &ConnectionProfile, session: &str) -> bool {
        self.inner.script_session_let_go(profile, session)
    }

    async fn script_transaction_state(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        ending: bool,
    ) -> StudioResult<Option<ScriptTransactionState>> {
        self.inner
            .script_transaction_state(profile, session, ending)
            .await
    }

    /// Nobody could end a script's transaction afterwards, so one whose COMMIT
    /// gets no entry is rolled back.
    async fn close_script_session(
        &self,
        profile: &ConnectionProfile,
        session: &str,
        commit: Option<bool>,
    ) -> StudioResult<bool> {
        let commits = commit == Some(true) && self.gate.covers(profile);
        if commits && let Err(refused) = self.gate.put(sent(profile, "COMMIT")).await {
            let undone = self
                .inner
                .close_script_session(profile, session, Some(false))
                .await;
            return Err(match undone {
                // What could not be undone matters more than why it had to be.
                Err(error @ StudioError::QueryExecutionMessage(_)) => {
                    tracing::error!(%refused, "a script was not committed");
                    error
                }
                _ => StudioError::Message(refused),
            });
        }
        let closed = self
            .inner
            .close_script_session(profile, session, commit)
            .await;
        if commits && let Err(error) = &closed {
            let how = how_an_end_failed(error, profile.database_type);
            self.gate
                .put_end(sent(profile, "COMMIT").subject(how))
                .await;
        }
        closed
    }

    async fn cancel(&self, task_id: &str) -> StudioResult<()> {
        self.inner.cancel(task_id).await
    }
}

struct RecordedRows {
    inner: Arc<dyn RowEditingService>,
    gate: Gate,
}

#[async_trait]
impl RowEditingService for RecordedRows {
    fn server_expressions_supported(&self) -> bool {
        self.inner.server_expressions_supported()
    }

    fn batch_commit_supported(&self) -> bool {
        self.inner.batch_commit_supported()
    }

    async fn open_session(
        &self,
        profile: &ConnectionProfile,
        request: RowEditOpenRequest,
    ) -> StudioResult<RowEditOpenOutcome> {
        self.inner.open_session(profile, request).await
    }

    async fn open_insert_session(
        &self,
        profile: &ConnectionProfile,
        request: RowEditOpenRequest,
    ) -> StudioResult<RowEditOpenOutcome> {
        self.inner.open_insert_session(profile, request).await
    }

    async fn fetch_row(
        &self,
        profile: &ConnectionProfile,
        target: &TableTarget,
        key: &[(String, sqlly_core::CellValue)],
    ) -> StudioResult<Option<(Vec<String>, Vec<sqlly_core::CellValue>)>> {
        self.inner.fetch_row(profile, target, key).await
    }

    async fn update_row(
        &self,
        profile: &ConnectionProfile,
        request: UpdateRowRequest,
    ) -> StudioResult<UpdateRowOutcome> {
        let sent = self
            .gate
            .admit_rows(profile, Some(&request.target), "update", 1)
            .await?;
        let result = self.inner.update_row(profile, request).await;
        self.gate
            .rows_ended(sent, result, |o| {
                matches!(o, UpdateRowOutcome::Updated { .. })
            })
            .await
    }

    async fn fk_search(
        &self,
        profile: &ConnectionProfile,
        request: FkSearchRequest,
    ) -> StudioResult<FkSearchResult> {
        self.inner.fk_search(profile, request).await
    }

    async fn fk_labels(
        &self,
        profile: &ConnectionProfile,
        request: FkLabelRequest,
    ) -> StudioResult<FkLabelResult> {
        self.inner.fk_labels(profile, request).await
    }

    async fn related_rows(
        &self,
        profile: &ConnectionProfile,
        request: RelatedRowsRequest,
    ) -> StudioResult<RelatedRowsResult> {
        self.inner.related_rows(profile, request).await
    }

    async fn insert_row(
        &self,
        profile: &ConnectionProfile,
        request: InsertRowRequest,
    ) -> StudioResult<InsertRowOutcome> {
        let sent = self
            .gate
            .admit_rows(profile, Some(&request.target), "insert", 1)
            .await?;
        let result = self.inner.insert_row(profile, request).await;
        self.gate
            .rows_ended(sent, result, |InsertRowOutcome::Inserted { .. }| true)
            .await
    }

    async fn delete_row(
        &self,
        profile: &ConnectionProfile,
        request: DeleteRowRequest,
    ) -> StudioResult<DeleteRowOutcome> {
        let sent = self
            .gate
            .admit_rows(profile, Some(&request.target), "delete", 1)
            .await?;
        let result = self.inner.delete_row(profile, request).await;
        self.gate
            .rows_ended(sent, result, |o| matches!(o, DeleteRowOutcome::Deleted))
            .await
    }

    async fn apply_batch(
        &self,
        profile: &ConnectionProfile,
        request: BatchRequest,
    ) -> StudioResult<BatchOutcome> {
        let batch = &request.batch;
        let (mut updates, mut inserts, mut deletes) = (0, 0, 0);
        let mut target = batch.target.as_ref();
        for op in &batch.ops {
            let (count, of) = match op {
                StagedOp::Update(request) => (&mut updates, &request.target),
                StagedOp::Insert(request) => (&mut inserts, &request.target),
                StagedOp::Delete { request, .. } => (&mut deletes, &request.target),
            };
            *count += 1;
            target = target.or(Some(of));
        }
        let what = format!("{updates} update, {inserts} insert, {deletes} delete");
        let sent = self
            .gate
            .admit_rows(profile, target, &what, batch.ops.len())
            .await?;
        let result = self.inner.apply_batch(profile, request).await;
        self.gate
            .rows_ended(sent, result, |o| {
                matches!(o, BatchOutcome::Committed { .. })
            })
            .await
    }
}

#[cfg(test)]
#[path = "changes_tests.rs"]
mod tests;

use std::io::Read;
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use serde::Serialize;
use sqlly_core::{ConnectionKind, ConnectionProfile, DatabaseType, DisplayMessage, StudioError};
use sqlly_lang::sqllex::{ScriptUnit, StreamSplitter, strip_leading_comments_for};
use sqlly_lang::sqlmodel::Dialect;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

use crate::query::{QueryEvent, QueryExecutor, ScriptTransactionState};
use crate::script_runner::reader::ChunkReader;
use crate::script_runner::transaction::{self, Effect, LeftOpen, Settles};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnError {
    Stop,
    Continue,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionMode {
    None,
    Single,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ErrorDecision {
    Retry,
    Skip,
    SkipAll,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRunOptions {
    pub dialect: Dialect,
    pub on_error: OnError,
    pub transaction: TransactionMode,
    pub coalesce_inserts: bool,
    pub session_key: String,
    pub coalesce_max_rows: usize,
    pub coalesce_max_bytes: usize,
    /// MySQL / MariaDB: remove or remap `DEFINER=` clauses before each
    /// statement is split and run. `None` runs the script as written.
    pub definer: Option<crate::mysql_definer::DefinerMode>,
}

impl ScriptRunOptions {
    pub fn coalesce_max_rows(&self) -> usize {
        self.coalesce_max_rows.max(1)
    }

    pub fn coalesce_max_bytes(&self) -> usize {
        self.coalesce_max_bytes.max(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptProgress {
    pub units_done: usize,
    pub units_failed: usize,
    pub units_skipped: usize,
    pub bytes_read: u64,
    pub total_bytes: u64,
    pub rows_affected: u64,
    pub current_line: u32,
    pub last_message: Option<String>,
    pub terminal: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptUnitFailure {
    pub ordinal: usize,
    pub start_line: u32,
    pub message: String,
    pub decision: ErrorDecision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScriptOutcome {
    pub units_total: usize,
    pub units_done: usize,
    pub units_failed: usize,
    pub units_skipped: usize,
    pub rows_affected: u64,
    pub elapsed_ms: u128,
    pub failures: Vec<ScriptUnitFailure>,
    /// What the server printed.
    pub messages: Vec<String>,
    /// What the runner itself has to say about the run, for the UI to
    /// translate; JSON carries the English text.
    #[serde(serialize_with = "english_texts")]
    pub notices: Vec<DisplayMessage>,
    pub cancelled: bool,
    pub stopped_on_error: bool,
    pub database_changed_to: Option<String>,
    pub transaction: ScriptTransaction,
}

/// What became of the transaction around the whole script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptTransaction {
    /// The run did not ask for one, or never got as far as beginning it.
    None,
    Committed,
    RolledBack,
    /// Some or all of the script's changes may have been kept; a notice says
    /// why SQLLY cannot tell.
    Unknown,
}

const MESSAGE_CAP: usize = 2_000;
const MAX_RETRIES: u32 = 5;

/// Cooperative cancel handle shared between the runner and its caller.
#[derive(Clone, Default)]
pub struct ScriptCancel(Arc<AtomicBool>);

impl ScriptCancel {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

pub fn decide_after_error(
    policy: OnError,
    asked: Option<ErrorDecision>,
    skip_all: bool,
    consecutive_retries: u32,
) -> ErrorDecision {
    if skip_all {
        return ErrorDecision::Skip;
    }
    if consecutive_retries >= MAX_RETRIES {
        return ErrorDecision::Stop;
    }
    match policy {
        OnError::Stop => ErrorDecision::Stop,
        OnError::Continue => ErrorDecision::Skip,
        OnError::Ask => asked.unwrap_or(ErrorDecision::Stop),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressThrottle {
    last_sent: Option<Instant>,
    min_interval: Duration,
}

impl ProgressThrottle {
    pub fn new(min_interval: Duration) -> Self {
        Self {
            last_sent: None,
            min_interval,
        }
    }

    pub fn should_send(&mut self, now: Instant, force: bool) -> bool {
        if force {
            self.last_sent = Some(now);
            return true;
        }
        match self.last_sent {
            None => {
                self.last_sent = Some(now);
                true
            }
            Some(last) if now.duration_since(last) >= self.min_interval => {
                self.last_sent = Some(now);
                true
            }
            _ => false,
        }
    }
}

pub fn begin_sql(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "BEGIN TRANSACTION",
        _ => "BEGIN",
    }
}

pub fn commit_sql() -> &'static str {
    "COMMIT"
}

pub fn rollback_sql() -> &'static str {
    "ROLLBACK"
}

/// Marks the single transaction on an executor that cannot pin its
/// connection: releasing it before the commit fails when the script ended up
/// on another connection, or outside the transaction.
const MARK: &str = "sqlly_script_run";

// Cohesive step signature; grouping args into a struct adds no clarity here.
#[allow(clippy::too_many_arguments)]
fn progress_snapshot(
    units_done: usize,
    units_failed: usize,
    units_skipped: usize,
    bytes_read: u64,
    total_bytes: u64,
    rows_affected: u64,
    current_line: u32,
    last_message: Option<String>,
    terminal: bool,
) -> ScriptProgress {
    ScriptProgress {
        units_done,
        units_failed,
        units_skipped,
        bytes_read,
        total_bytes,
        rows_affected,
        current_line,
        last_message,
        terminal,
    }
}

async fn send_progress(
    tx: &mpsc::Sender<ScriptProgress>,
    throttle: &mut ProgressThrottle,
    force: bool,
    snap: ScriptProgress,
) {
    if throttle.should_send(Instant::now(), force) {
        let _ = tx.send(snap).await;
    }
}

pub fn coalesce_inserts(
    db: DatabaseType,
    units: &[ScriptUnit],
    max_rows: usize,
    max_bytes: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < units.len() {
        if let Some((sql, consumed)) = try_coalesce_group(db, &units[i..], max_rows, max_bytes) {
            out.push(sql);
            i += consumed;
        } else {
            out.push(units[i].text.clone());
            i += 1;
        }
    }
    out
}

fn try_coalesce_group(
    db: DatabaseType,
    units: &[ScriptUnit],
    max_rows: usize,
    max_bytes: usize,
) -> Option<(String, usize)> {
    // Comments above the first INSERT lead the merged batch; a later INSERT
    // with its own comment starts a new batch so its comment is kept.
    let first_text = &units[0].text;
    let first_body = strip_leading_comments_for(db, first_text);
    let comments = first_text[..first_text.len() - first_body.len()].to_string();
    let first = parse_insert_prefix(first_body)?;
    let mut tuples = vec![first.values];
    let prefix = first.prefix;
    let mut count = 1usize;
    for unit in units.iter().skip(1) {
        if strip_leading_comments_for(db, &unit.text).len() != unit.text.trim_start().len() {
            break;
        }
        let parsed = parse_insert_prefix(&unit.text)?;
        if parsed.prefix != prefix {
            break;
        }
        tuples.push(parsed.values);
        count += 1;
        if count > max_rows {
            tuples.pop();
            count -= 1;
            break;
        }
        let joined = format!("{prefix} {}", tuples.join(", "));
        if joined.len() > max_bytes {
            tuples.pop();
            count -= 1;
            break;
        }
    }
    if count <= 1 {
        return None;
    }
    Some((format!("{comments}{prefix} {}", tuples.join(", ")), count))
}

struct InsertParts {
    prefix: String,
    values: String,
}

fn parse_insert_prefix(sql: &str) -> Option<InsertParts> {
    let trimmed = sql.trim();
    let upper = trimmed.to_ascii_uppercase();
    if !upper.starts_with("INSERT INTO") {
        return None;
    }
    let values_idx = upper.rfind(" VALUES")?;
    if upper[values_idx..].contains("SELECT") {
        return None;
    }
    let prefix = normalize_ws(&trimmed[..values_idx + " VALUES".len()]);
    let values = trimmed[values_idx + " VALUES".len()..]
        .trim()
        .trim_end_matches(';')
        .trim();
    if !values.starts_with('(') {
        return None;
    }
    Some(InsertParts {
        prefix,
        values: values.to_string(),
    })
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn discard_spill_manifest(manifest: &crate::query::SpillManifestData) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        for rs in &manifest.result_sets {
            std::fs::remove_file(&rs.spill_file).ok();
            std::fs::remove_file(format!("{}.idx", rs.spill_file)).ok();
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = manifest;
    }
}

// Cohesive step signature; grouping args into a struct adds no clarity here.
#[allow(clippy::too_many_arguments)]
pub async fn run_script<R: Read + Send>(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    mut reader: ChunkReader<R>,
    total_bytes: u64,
    options: &ScriptRunOptions,
    progress: mpsc::Sender<ScriptProgress>,
    cancel: ScriptCancel,
    mut on_error: impl FnMut(
        &ScriptUnitFailure,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = ErrorDecision> + Send + '_>,
    > + Send,
) -> Result<ScriptOutcome, StudioError> {
    let started = Instant::now();
    let mut splitter = StreamSplitter::new(options.dialect).for_database(profile.database_type);
    let mut pending_units: Vec<ScriptUnit> = Vec::new();
    let mut units_done = 0usize;
    let mut units_failed = 0usize;
    let mut units_skipped = 0usize;
    let mut rows_affected = 0u64;
    let mut failures = Vec::new();
    let mut messages = Vec::new();
    let mut notices: Vec<DisplayMessage> = Vec::new();
    let mut database_changed_to = None::<String>;
    let mut cancelled = false;
    let mut stopped_on_error = false;
    let mut skip_all = false;
    let mut throttle = ProgressThrottle::new(Duration::from_millis(100));
    let mut in_transaction = false;
    let mut transaction_result = ScriptTransaction::None;
    // The line of a statement that can commit by itself and was cut off.
    let mut interrupted_at = None::<u32>;
    // The line of a statement that may have ended the transaction and begun
    // another, on a server that cannot tell the two apart.
    let mut untraced_at = None::<u32>;
    // MySQL and MariaDB: whether anything ran that may have changed
    // something, and whether it may still wait for the script's own COMMIT.
    let mysql = profile.database_type.connection_kind() == ConnectionKind::MySqlWire;
    let mut may_have_changed = false;
    let mut unsaved = false;
    // Redshift cannot say whether the script left a transaction open.
    let redshift = profile.database_type.connection_kind() == ConnectionKind::RedshiftWire;
    let mut left_open = LeftOpen::No;
    // The rollback happened out of sight, so nothing reported what it could
    // not undo.
    let mut unseen_rollback = false;
    let mut current_line = 1u32;
    // A `USE` ends the unit's connection (it no longer matches its pool
    // key), so later units must open theirs at the new database.
    let mut session_profile = profile.clone();

    send_progress(
        &progress,
        &mut throttle,
        false,
        progress_snapshot(
            units_done,
            units_failed,
            units_skipped,
            reader.bytes_read.min(total_bytes),
            total_bytes,
            rows_affected,
            current_line,
            messages.last().cloned(),
            false,
        ),
    )
    .await;

    if cancel.is_cancelled() {
        cancelled = true;
    }

    let mut definer = options
        .definer
        .map(crate::mysql_definer::DefinerRewriter::new);
    while let Some(chunk) = reader.next_chunk()? {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        let chunk = match definer.as_mut() {
            Some(rewriter) => {
                String::from_utf8_lossy(&rewriter.push(chunk.as_bytes())).into_owned()
            }
            None => chunk,
        };
        let mut fresh = Vec::new();
        splitter.push(&chunk, &mut fresh);
        pending_units.extend(fresh);
    }

    if !cancelled {
        if let Some(rewriter) = definer.as_mut() {
            let tail = String::from_utf8_lossy(&rewriter.finish()).into_owned();
            let mut fresh = Vec::new();
            splitter.push(&tail, &mut fresh);
            pending_units.extend(fresh);
        }
        splitter
            .finish(&mut pending_units)
            .map_err(StudioError::InvalidInput)?;
    }

    let units = std::mem::take(&mut pending_units);
    let units_total = units.len();
    let single = options.transaction == TransactionMode::Single;
    if single
        && !cancelled
        && let Some(reason) = transaction::single_transaction_refusal(profile, &units)
    {
        return Err(StudioError::InvalidInputMessage(reason));
    }

    let sql_units = if options.coalesce_inserts && options.dialect != Dialect::SqlServer {
        coalesce_inserts(
            profile.database_type,
            &units,
            options.coalesce_max_rows(),
            options.coalesce_max_bytes(),
        )
    } else {
        units.iter().map(|u| u.text.clone()).collect()
    };

    // One connection for the whole script where the executor can pin one:
    // the script's own transactions, temporary tables and USE then last
    // across batches, as in sqlcmd. Opened only once the script is read and
    // split, so a file that cannot be read leaves no connection behind.
    let pinned = !cancelled
        && queries
            .open_script_session(profile, &options.session_key, single)
            .await?;
    if pinned {
        in_transaction = single;
    } else if !cancelled && single {
        // The pools of the other engines give each statement a connection
        // without the transaction.
        if !matches!(
            profile.database_type.connection_kind(),
            ConnectionKind::PostgresWire | ConnectionKind::MySqlWire
        ) {
            return Err(StudioError::InvalidInputMessage(DisplayMessage::new(
                "services.script_runner.single_not_pinned",
                "SQLly cannot hold one connection for the whole script here, so it cannot run it as one transaction. Run it without the single transaction.",
            )));
        }
        for sql in [
            begin_sql(options.dialect).to_string(),
            format!("SAVEPOINT {MARK}"),
        ] {
            execute_unit(
                queries,
                profile,
                &options.session_key,
                &sql,
                &cancel,
                false,
                &mut rows_affected,
                &mut messages,
                &mut database_changed_to,
            )
            .await
            .map_err(|failure| StudioError::QueryExecution(failure.into_message()))?;
        }
        in_transaction = true;
    }

    'units: for (idx, sql) in sql_units.into_iter().enumerate() {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if !pinned
            && matches!(options.dialect, Dialect::SqlServer | Dialect::MySql)
            && !follow_database(
                &mut session_profile,
                database_changed_to.as_deref(),
                &mut in_transaction,
                &mut notices,
            )
        {
            stopped_on_error = true;
            transaction_result = ScriptTransaction::RolledBack;
            break;
        }
        let unit_meta = units.get(idx).or_else(|| units.last());
        let ordinal = unit_meta.map(|u| u.ordinal).unwrap_or(idx);
        let start_line = unit_meta.map(|u| u.start_line).unwrap_or(1);
        current_line = unit_meta.map(|u| u.end_line).unwrap_or(current_line);

        // On the pinned session the engine compares the database after a
        // `USE` with the one the run started in, and says nothing when they
        // match: a unit that may switch databases and reports no change has
        // gone back to the starting database.
        #[cfg(not(target_arch = "wasm32"))]
        let confirms_database = pinned && sqlly_engines::may_change_database(&sql, options.dialect);
        #[cfg(target_arch = "wasm32")]
        let confirms_database = false;
        let mut consecutive_retries = 0u32;
        loop {
            if cancel.is_cancelled() {
                cancelled = true;
                break 'units;
            }
            // Before a retry too: another connection would run the statement
            // outside the script's transaction and settings.
            if pinned && queries.script_session_lost(profile, &options.session_key) {
                stopped_on_error = true;
                notices.push(session_over(queries, profile, options));
                if std::mem::take(&mut in_transaction) {
                    transaction_result = ScriptTransaction::RolledBack;
                }
                break 'units;
            }
            let mut unit_database = None;
            if mysql {
                let effect = transaction::effect(&sql);
                may_have_changed |= effect != Effect::Nothing;
                unsaved |= effect == Effect::Change;
            }
            let result = execute_unit(
                queries,
                &session_profile,
                &options.session_key,
                &sql,
                &cancel,
                true,
                &mut rows_affected,
                &mut messages,
                &mut unit_database,
            )
            .await;
            if redshift && !single {
                left_open = left_open.after(&sql, result.is_ok());
            }
            if unsaved && result.is_ok() {
                unsaved = match transaction::settles(profile.database_type, &sql) {
                    Settles::Yes => false,
                    Settles::Perhaps if pinned && !single => {
                        queries
                            .script_transaction_state(profile, &options.session_key, false)
                            .await
                            .ok()
                            .flatten()
                            != Some(ScriptTransactionState::Ended)
                    }
                    _ => true,
                };
            }
            if unit_database.is_some() {
                database_changed_to = unit_database;
            } else if confirms_database
                && !queries.script_session_lost(profile, &options.session_key)
            {
                database_changed_to = None;
            }
            // Cut off in the middle, nothing says how far it came.
            let cut_off = match &result {
                Err(UnitFailure::Cancelled) => true,
                _ if pinned => queries.script_session_lost(profile, &options.session_key),
                other => other.is_err(),
            };
            if in_transaction
                && cut_off
                && transaction::may_hide_commit(profile.database_type, &sql)
            {
                interrupted_at = Some(start_line);
            }
            if matches!(result, Err(UnitFailure::Cancelled)) {
                cancelled = true;
                break 'units;
            }
            let state = if pinned
                && in_transaction
                && (result.is_err()
                    || transaction::may_end_transaction(profile.database_type, &sql))
                && !queries.script_session_lost(profile, &options.session_key)
            {
                queries
                    .script_transaction_state(profile, &options.session_key, false)
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let ended = state == Some(ScriptTransactionState::Ended);
            if state == Some(ScriptTransactionState::Untraceable)
                && transaction::may_hide_commit(profile.database_type, &sql)
            {
                untraced_at = Some(start_line);
            }
            if ended {
                stopped_on_error = true;
                in_transaction = false;
                transaction_result = ScriptTransaction::Unknown;
                notices.push(transaction_ended(start_line));
            }
            match result {
                Ok(()) => {
                    units_done += 1;
                    send_progress(
                        &progress,
                        &mut throttle,
                        false,
                        progress_snapshot(
                            units_done,
                            units_failed,
                            units_skipped,
                            reader.bytes_read.min(total_bytes),
                            total_bytes,
                            rows_affected,
                            current_line,
                            messages.last().cloned(),
                            false,
                        ),
                    )
                    .await;
                    if ended {
                        break 'units;
                    }
                    break;
                }
                Err(failure) => {
                    let message = failure.into_message();
                    units_failed += 1;
                    let failure = ScriptUnitFailure {
                        ordinal,
                        start_line,
                        message: message.clone(),
                        decision: ErrorDecision::Stop,
                    };
                    // Nothing is left to continue in: the transaction or the
                    // connection is gone.
                    let over = ended
                        || (in_transaction && !pinned)
                        || (pinned && queries.script_session_lost(profile, &options.session_key));
                    let asked = if over {
                        None
                    } else if skip_all {
                        Some(ErrorDecision::Skip)
                    } else if options.on_error == OnError::Ask {
                        Some(on_error(&failure).await)
                    } else {
                        None
                    };
                    let decision = if over {
                        ErrorDecision::Stop
                    } else {
                        decide_after_error(options.on_error, asked, skip_all, consecutive_retries)
                    };
                    if matches!(decision, ErrorDecision::SkipAll) {
                        skip_all = true;
                    }
                    match decision {
                        ErrorDecision::Retry => {
                            consecutive_retries += 1;
                            units_failed -= 1;
                            continue;
                        }
                        ErrorDecision::Skip | ErrorDecision::SkipAll => {
                            units_skipped += 1;
                            failures.push(ScriptUnitFailure {
                                decision,
                                ..failure
                            });
                            send_progress(
                                &progress,
                                &mut throttle,
                                true,
                                progress_snapshot(
                                    units_done,
                                    units_failed,
                                    units_skipped,
                                    reader.bytes_read.min(total_bytes),
                                    total_bytes,
                                    rows_affected,
                                    current_line,
                                    messages.last().cloned(),
                                    false,
                                ),
                            )
                            .await;
                            break;
                        }
                        ErrorDecision::Stop => {
                            stopped_on_error = true;
                            failures.push(ScriptUnitFailure {
                                decision,
                                ..failure
                            });
                            send_progress(
                                &progress,
                                &mut throttle,
                                true,
                                progress_snapshot(
                                    units_done,
                                    units_failed,
                                    units_skipped,
                                    reader.bytes_read.min(total_bytes),
                                    total_bytes,
                                    rows_affected,
                                    current_line,
                                    messages.last().cloned(),
                                    false,
                                ),
                            )
                            .await;
                            break 'units;
                        }
                    }
                }
            }
        }
    }

    if cancel.is_cancelled() && in_transaction {
        // Pressed while the last statement ran: nothing is committed yet.
        cancelled = true;
    }
    if pinned {
        let lost = queries.script_session_lost(profile, &options.session_key);
        if lost && !cancelled && !notices.iter().any(is_connection_lost_notice) {
            stopped_on_error = true;
            notices.push(session_over(queries, profile, options));
        }
        let mut commit = None;
        if in_transaction {
            let mut keep = !(cancelled || stopped_on_error);
            let mut ended = false;
            if keep {
                match queries
                    .script_transaction_state(profile, &options.session_key, true)
                    .await
                {
                    Ok(Some(ScriptTransactionState::Ended)) => {
                        ended = true;
                        stopped_on_error = true;
                        transaction_result = ScriptTransaction::Unknown;
                        notices.push(transaction_ended(current_line));
                    }
                    Ok(Some(ScriptTransactionState::Aborted)) => {
                        keep = false;
                        stopped_on_error = true;
                        notices.push(DisplayMessage::new(
                            "services.script_runner.transaction_aborted",
                            "A failed statement made the transaction unusable, so it could not be committed.",
                        ));
                    }
                    Ok(
                        Some(ScriptTransactionState::Open | ScriptTransactionState::Untraceable)
                        | None,
                    ) => {}
                    Err(_) => {
                        keep = false;
                        stopped_on_error = true;
                        notices.push(session_over(queries, profile, options));
                    }
                }
            }
            if !ended {
                commit = Some(keep);
            }
        }
        // Nothing can ask what the rollback left behind once it is gone.
        unseen_rollback = queries.script_session_lost(profile, &options.session_key);
        let closed = queries
            .close_script_session(profile, &options.session_key, commit)
            .await;
        match closed.map(|had_open| had_open || left_open == LeftOpen::Yes) {
            // With autocommit off, MySQL opens a transaction for the last
            // SELECT too.
            Ok(true) if mysql && commit.is_none() && !unsaved => {
                notices.push(DisplayMessage::new(
                    "services.script_runner.only_reads_left_open",
                    "The script ended with an open transaction in which it only read, so SQLly rolled it back. Anything a view or function wrote in it is lost.",
                ));
            }
            // Work the script left uncommitted is gone: not a success.
            Ok(true) => {
                stopped_on_error = true;
                if commit.is_some() {
                    transaction_result = ScriptTransaction::RolledBack;
                }
                notices.push(DisplayMessage::new(
                    "services.script_runner.left_transaction_open",
                    "The script left a transaction open, so it was rolled back and nothing in it was kept.",
                ));
            }
            Ok(false) => {
                transaction_result = match commit {
                    Some(true) => ScriptTransaction::Committed,
                    Some(false) => ScriptTransaction::RolledBack,
                    None if left_open == LeftOpen::Unclear => {
                        stopped_on_error = true;
                        notices.push(DisplayMessage::new(
                            "services.script_runner.left_open_unclear",
                            "SQLly cannot tell whether the script left a transaction open: after its BEGIN it ran a CALL or TRUNCATE, which may commit, and no COMMIT followed. Some of its changes may not have been kept, so check the database.",
                        ));
                        ScriptTransaction::Unknown
                    }
                    None => transaction_result,
                };
            }
            Err(error) => {
                stopped_on_error = true;
                notices.push(error.message());
                if commit.is_some() {
                    transaction_result = match error {
                        StudioError::Connection(_) => {
                            notices.push(outcome_unknown());
                            ScriptTransaction::Unknown
                        }
                        // The rollback could not undo everything.
                        StudioError::QueryExecutionMessage(_) => ScriptTransaction::Unknown,
                        _ => {
                            unseen_rollback = true;
                            ScriptTransaction::RolledBack
                        }
                    };
                }
            }
        }
    } else {
        if !stopped_on_error
            && matches!(options.dialect, Dialect::SqlServer | Dialect::MySql)
            && !follow_database(
                &mut session_profile,
                database_changed_to.as_deref(),
                &mut in_transaction,
                &mut notices,
            )
        {
            stopped_on_error = true;
            transaction_result = ScriptTransaction::RolledBack;
        }
        if in_transaction {
            let mut run = async |sql: &str| {
                execute_unit(
                    queries,
                    &session_profile,
                    &options.session_key,
                    sql,
                    &cancel,
                    false,
                    &mut rows_affected,
                    &mut messages,
                    &mut database_changed_to,
                )
                .await
            };
            let keep = !(cancelled || stopped_on_error);
            unseen_rollback = true;
            let marked = !keep || run(&format!("RELEASE SAVEPOINT {MARK}")).await.is_ok();
            transaction_result = if !keep || !marked {
                // After a failure the connection may be a new one, with
                // nothing to roll back: closing the old one did that.
                let _ = run(rollback_sql()).await;
                if marked {
                    ScriptTransaction::RolledBack
                } else {
                    stopped_on_error = true;
                    notices.push(transaction_ended(current_line));
                    ScriptTransaction::Unknown
                }
            } else {
                match run(commit_sql()).await {
                    Ok(()) => ScriptTransaction::Committed,
                    Err(UnitFailure::NotSent(message)) => {
                        stopped_on_error = true;
                        notices.push(DisplayMessage::raw(message));
                        if run(rollback_sql()).await.is_ok() {
                            ScriptTransaction::RolledBack
                        } else {
                            notices.push(outcome_unknown());
                            ScriptTransaction::Unknown
                        }
                    }
                    Err(failure) => {
                        // A COMMIT that was refused left it open.
                        let _ = run(rollback_sql()).await;
                        stopped_on_error = true;
                        notices.push(DisplayMessage::raw(failure.into_message()));
                        notices.push(outcome_unknown());
                        ScriptTransaction::Unknown
                    }
                }
            };
        }
    }
    if let Some(line) = interrupted_at
        && transaction_result == ScriptTransaction::RolledBack
    {
        transaction_result = ScriptTransaction::Unknown;
        notices.push(transaction_interrupted(line));
    }
    if let Some(line) = untraced_at
        && matches!(
            transaction_result,
            ScriptTransaction::RolledBack | ScriptTransaction::Committed
        )
    {
        transaction_result = ScriptTransaction::Unknown;
        notices.push(transaction_untraced(line));
    }
    if transaction_result == ScriptTransaction::RolledBack && unseen_rollback && may_have_changed {
        transaction_result = ScriptTransaction::Unknown;
        notices.push(DisplayMessage::new(
            "services.script_runner.rollback_unchecked",
            "The connection ended before SQLly could check the rollback. Tables without transactions (MyISAM, for example) keep what the script changed. Before you run it again, look for its changes in the tables it uses; SHOW TABLE STATUS lists the engine of each table.",
        ));
    }
    if transaction_result == ScriptTransaction::RolledBack {
        notices.push(DisplayMessage::new(
            "services.script_runner.rolled_back",
            "The transaction was rolled back: none of the script's changes were kept.",
        ));
    }
    if pinned && !single {
        notices.extend(
            units
                .iter()
                .take(units_done + units_failed)
                .find_map(|unit| transaction::ineffective_rollback(profile.database_type, unit)),
        );
    }

    if messages.len() > MESSAGE_CAP {
        let dropped = messages.len() - MESSAGE_CAP;
        messages = messages.split_off(messages.len() - MESSAGE_CAP);
        messages.insert(0, format!("({dropped} earlier messages omitted)"));
    }

    send_progress(
        &progress,
        &mut throttle,
        true,
        progress_snapshot(
            units_done,
            units_failed,
            units_skipped,
            reader.bytes_read.min(total_bytes),
            total_bytes,
            rows_affected,
            current_line,
            messages.last().cloned(),
            true,
        ),
    )
    .await;

    Ok(ScriptOutcome {
        units_total,
        units_done,
        units_failed,
        units_skipped,
        rows_affected,
        elapsed_ms: started.elapsed().as_millis(),
        failures,
        messages,
        notices,
        cancelled,
        stopped_on_error,
        database_changed_to,
        transaction: transaction_result,
    })
}

fn connection_lost() -> DisplayMessage {
    DisplayMessage::new(
        "services.script_runner.connection_lost",
        "Stopped: the connection to the server was lost, and the server rolled back the transaction it had open.",
    )
}

fn stopped_at_time_limit() -> DisplayMessage {
    DisplayMessage::new(
        "services.script_runner.stopped_at_time_limit",
        "Stopped: the time limit ran out just as a statement ended, so that statement may have been carried out. SQLly closed the connection, and the server rolls back what was not committed.",
    )
}

fn session_over(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    options: &ScriptRunOptions,
) -> DisplayMessage {
    if queries.script_session_let_go(profile, &options.session_key) {
        stopped_at_time_limit()
    } else {
        connection_lost()
    }
}

fn is_connection_lost_notice(notice: &DisplayMessage) -> bool {
    *notice == connection_lost() || *notice == stopped_at_time_limit()
}

fn transaction_ended(line: u32) -> DisplayMessage {
    DisplayMessage::new(
        "services.script_runner.transaction_ended",
        format!(
            "Stopped: the statement on line {line} ended the transaction around the script. The changes made up to there may have been kept, so check the database before you run the script again."
        ),
    )
    .with_arg("line", line.to_string())
}

fn transaction_interrupted(line: u32) -> DisplayMessage {
    DisplayMessage::new(
        "services.script_runner.transaction_interrupted",
        format!(
            "The statement on line {line} was interrupted, and it may have committed by itself before that. SQLly cannot tell whether changes were kept, so check the database before you run the script again."
        ),
    )
    .with_arg("line", line.to_string())
}

fn transaction_untraced(line: u32) -> DisplayMessage {
    DisplayMessage::new(
        "services.script_runner.transaction_untraced",
        format!(
            "The statement on line {line} may have committed or rolled back by itself, and this server version cannot tell. Check the database before you run the script again."
        ),
    )
    .with_arg("line", line.to_string())
}

fn outcome_unknown() -> DisplayMessage {
    DisplayMessage::new(
        "services.script_runner.transaction_unknown",
        "SQLly cannot tell whether the script's changes were kept, because the commit got no answer. Check the database before you run the script again.",
    )
}

fn english_texts<S: serde::Serializer>(
    notices: &[DisplayMessage],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(notices.iter().map(DisplayMessage::fallback))
}

/// Moves later units to the database a `USE` switched to. Inside the
/// single transaction that is impossible: the connection holding it was
/// closed, which rolled it back, so the run must stop (`false`).
fn follow_database(
    session_profile: &mut ConnectionProfile,
    changed_to: Option<&str>,
    in_transaction: &mut bool,
    notices: &mut Vec<DisplayMessage>,
) -> bool {
    let Some(name) = changed_to else {
        return true;
    };
    if session_profile.database.as_deref() == Some(name) {
        return true;
    }
    if *in_transaction {
        *in_transaction = false;
        notices.push(
            DisplayMessage::new(
                "services.script_runner.use_ended_transaction",
                format!(
                    "Stopped: USE {name} closed the connection holding the single transaction, so everything before it was rolled back. Run scripts that switch databases without the single-transaction option."
                ),
            )
            .with_arg("database", name),
        );
        return false;
    }
    session_profile.database = Some(name.to_string());
    true
}

enum UnitFailure {
    /// The user stopped the run.
    Cancelled,
    /// It could not be put on the audit log, so it was not sent.
    NotSent(String),
    Error(String),
}

impl UnitFailure {
    fn into_message(self) -> String {
        match self {
            Self::Cancelled => "cancelled".into(),
            Self::NotSent(message) | Self::Error(message) => message,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
use crate::audit_trail::changes::is_not_recorded;

/// The browser version keeps no audit log.
#[cfg(target_arch = "wasm32")]
fn is_not_recorded(_: &sqlly_core::StudioError) -> bool {
    false
}

/// How often a running statement looks whether the user pressed Cancel.
#[cfg(not(target_arch = "wasm32"))]
const CANCEL_POLL: Duration = Duration::from_millis(100);

// Cohesive step signature; grouping args into a struct adds no clarity here.
#[allow(clippy::too_many_arguments)]
async fn execute_unit(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    session_key: &str,
    sql: &str,
    cancel: &ScriptCancel,
    honor_cancel: bool,
    rows_affected: &mut u64,
    messages: &mut Vec<String>,
    database_changed_to: &mut Option<String>,
) -> Result<(), UnitFailure> {
    let handle = queries
        .execute_in_session(profile, Some(session_key), sql, 16)
        .await
        .map_err(|e| {
            if is_not_recorded(&e) {
                UnitFailure::NotSent(e.to_string())
            } else {
                UnitFailure::Error(e.to_string())
            }
        })?;
    let task_id = handle.task_id.clone();
    let mut events = handle.events;
    loop {
        if honor_cancel && cancel.is_cancelled() {
            let _ = queries.cancel(&task_id).await;
            return Err(UnitFailure::Cancelled);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let Ok(event) = tokio::time::timeout(CANCEL_POLL, events.recv()).await else {
            continue;
        };
        #[cfg(target_arch = "wasm32")]
        let event = events.recv().await;
        match event {
            Some(QueryEvent::RowCount {
                rows_affected: n, ..
            }) => *rows_affected += n,
            Some(QueryEvent::Message { text }) => messages.push(text),
            Some(QueryEvent::DatabaseChanged { name }) => *database_changed_to = Some(name),
            Some(QueryEvent::SpillManifest { manifest }) => discard_spill_manifest(&manifest),
            Some(QueryEvent::Error { message }) => return Err(UnitFailure::Error(message)),
            Some(QueryEvent::Completed { .. }) => return Ok(()),
            Some(QueryEvent::Cancelled) | None => {
                return Err(UnitFailure::Error(
                    "The statement was stopped before it finished.".into(),
                ));
            }
            Some(QueryEvent::Rows { .. })
            | Some(QueryEvent::TruncatedCells { .. })
            | Some(QueryEvent::ResultSet { .. })
            | Some(QueryEvent::RowsProgress { .. })
            | Some(QueryEvent::SpillWindow { .. })
            | Some(QueryEvent::ServerStatistics { .. })
            | Some(QueryEvent::Visualization { .. })
            | Some(QueryEvent::Started) => {}
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn open_script_file(
    path: &std::path::Path,
) -> std::io::Result<(ChunkReader<std::fs::File>, u64)> {
    let file = std::fs::File::open(path)?;
    let total_bytes = file.metadata()?.len();
    Ok((ChunkReader::new(file), total_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn later_units_follow_a_use_unless_a_transaction_is_open() {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "localhost",
            "sa",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database = Some("master".into());
        let mut messages: Vec<DisplayMessage> = Vec::new();
        let mut in_transaction = false;
        assert!(follow_database(
            &mut profile,
            None,
            &mut in_transaction,
            &mut messages
        ));
        assert!(follow_database(
            &mut profile,
            Some("Shop"),
            &mut in_transaction,
            &mut messages
        ));
        assert_eq!(profile.database.as_deref(), Some("Shop"));
        assert!(messages.is_empty());

        let mut in_transaction = true;
        assert!(follow_database(
            &mut profile,
            Some("Shop"),
            &mut in_transaction,
            &mut messages
        ));
        assert!(in_transaction, "no change, nothing lost");
        assert!(!follow_database(
            &mut profile,
            Some("Other"),
            &mut in_transaction,
            &mut messages
        ));
        assert!(!in_transaction);
        assert_eq!(
            messages[0].key(),
            Some("services.script_runner.use_ended_transaction")
        );
        assert!(messages[0].contains("rolled back"), "{messages:?}");
        assert_eq!(profile.database.as_deref(), Some("Shop"));
    }

    #[test]
    fn decide_after_error_matrix() {
        assert_eq!(
            decide_after_error(OnError::Stop, None, false, 0),
            ErrorDecision::Stop
        );
        assert_eq!(
            decide_after_error(OnError::Continue, None, false, 0),
            ErrorDecision::Skip
        );
        assert_eq!(
            decide_after_error(OnError::Ask, Some(ErrorDecision::Retry), false, 0),
            ErrorDecision::Retry
        );
        assert_eq!(
            decide_after_error(OnError::Ask, Some(ErrorDecision::SkipAll), false, 0),
            ErrorDecision::SkipAll
        );
        assert_eq!(
            decide_after_error(OnError::Ask, Some(ErrorDecision::Retry), true, 0),
            ErrorDecision::Skip
        );
        assert_eq!(
            decide_after_error(OnError::Ask, Some(ErrorDecision::Retry), false, 5),
            ErrorDecision::Stop
        );
    }

    #[test]
    fn progress_throttle_cadence() {
        let mut t = ProgressThrottle::new(Duration::from_millis(100));
        let start = Instant::now();
        assert!(t.should_send(start, false));
        assert!(!t.should_send(start + Duration::from_millis(50), false));
        assert!(t.should_send(start + Duration::from_millis(100), false));
        assert!(t.should_send(start + Duration::from_millis(110), true));
    }

    #[test]
    fn coalesce_adjacent_inserts() {
        let units = vec![
            unit("INSERT INTO t (a,b) VALUES (1,2)"),
            unit("INSERT INTO t (a,b) VALUES (3,4)"),
            unit("INSERT INTO t (a,b) VALUES (5,6)"),
        ];
        let merged = coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].contains("(1,2)"));
        assert!(merged[0].contains("(3,4)"));
        assert!(merged[0].contains("(5,6)"));
    }

    #[test]
    fn coalesce_different_columns_not_merged() {
        let units = vec![
            unit("INSERT INTO t (a) VALUES (1)"),
            unit("INSERT INTO t (a,b) VALUES (2,3)"),
        ];
        assert_eq!(
            coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024).len(),
            2
        );
    }

    #[test]
    fn coalesce_non_insert_between_splits() {
        let units = vec![
            unit("INSERT INTO t (a) VALUES (1)"),
            unit("SELECT 1"),
            unit("INSERT INTO t (a) VALUES (2)"),
        ];
        assert_eq!(
            coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024).len(),
            3
        );
    }

    #[test]
    fn coalesce_insert_select_passes_through() {
        let units = vec![unit("INSERT INTO t SELECT 1")];
        assert_eq!(
            coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024).len(),
            1
        );
        assert_eq!(
            coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024)[0],
            units[0].text
        );
    }

    #[test]
    fn coalesce_keeps_a_leading_comment_and_stops_at_a_commented_insert() {
        // Statements keep the comments above them now; a dump's section
        // comment must not stop the inserts below it from batching, and a
        // comment further down must not be swallowed by a merged batch.
        let units = vec![
            unit("-- Data for t\nINSERT INTO t (a) VALUES (1)"),
            unit("INSERT INTO t (a) VALUES (2)"),
            unit("/* part two */\nINSERT INTO t (a) VALUES (3)"),
            unit("INSERT INTO t (a) VALUES (4)"),
        ];
        let merged = coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024);
        assert_eq!(
            merged,
            vec![
                "-- Data for t\nINSERT INTO t (a) VALUES (1), (2)".to_string(),
                "/* part two */\nINSERT INTO t (a) VALUES (3), (4)".to_string(),
            ]
        );
    }

    /// MySQL rejects the first piece; the INSERT after it must not go with it.
    #[test]
    fn coalesce_leaves_a_piece_mysql_rejects_alone() {
        let units = [
            unit("--x\nINSERT INTO t VALUES (1)"),
            unit("INSERT INTO t VALUES (2)"),
        ];
        assert_eq!(
            coalesce_inserts(DatabaseType::MySql, &units, 500, 1024).len(),
            2
        );
        assert_eq!(
            coalesce_inserts(DatabaseType::ClickHouse, &units, 500, 1024).len(),
            1
        );
    }

    #[test]
    fn coalesce_treats_hash_comments_as_comments_on_mysql_only() {
        // A dump's `# Data for t` section header is a comment on MySQL, so
        // the INSERTs under it batch; on other engines `#` is code and the
        // unit passes through untouched.
        let units = vec![
            unit("# Data for t\nINSERT INTO t (a) VALUES (1)"),
            unit("INSERT INTO t (a) VALUES (2)"),
            unit("# part two\nINSERT INTO t (a) VALUES (3)"),
            unit("INSERT INTO t (a) VALUES (4)"),
        ];
        let merged = coalesce_inserts(DatabaseType::MySql, &units, 500, 1024 * 1024);
        assert_eq!(
            merged,
            vec![
                "# Data for t\nINSERT INTO t (a) VALUES (1), (2)".to_string(),
                "# part two\nINSERT INTO t (a) VALUES (3), (4)".to_string(),
            ]
        );
        let merged = coalesce_inserts(DatabaseType::Postgres, &units, 500, 1024 * 1024);
        assert_eq!(merged.len(), 4, "{merged:#?}");
        assert_eq!(merged[0], units[0].text);
    }

    fn unit(text: &str) -> ScriptUnit {
        ScriptUnit {
            text: text.to_string(),
            start_line: 1,
            end_line: 1,
            ordinal: 0,
        }
    }
}

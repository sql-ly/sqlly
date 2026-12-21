//! One statement's life: submit, wait, download, cancel.
//!
//! Two rules shape this module. A statement the user no longer waits for must
//! stop on the server too, however the run ended: Cancel, a timeout, a closed
//! tab that drops the future. And a submit whose reply was lost is never sent
//! again: the API takes no request id that would make a repeat harmless, so
//! the run is reported as unknown instead.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::json;
use sqlly_core::{DisplayMessage, StudioError, StudioResult};
use tokio::sync::Notify;

use super::api::{self, Chunk, Delivery, Link, Malformed, State, Statement, Target, TextRow};
use super::http::{Api, CallError, Verb};

/// Message key of a run whose submit got no usable reply.
pub const RUN_UNKNOWN_KEY: &str = "services.databricks.errors.run_unknown";

/// How long Cancel waits for a submit still under way to say which statement
/// to cancel, and then for the server to confirm it.
const CANCEL_PATIENCE: Duration = if cfg!(test) {
    Duration::from_millis(50)
} else {
    Duration::from_secs(5)
};

/// A link with less time left than this is replaced before it is used.
const LINK_MARGIN: Duration = Duration::from_secs(30);

/// Result files fetched ahead of the one being read.
const CHUNKS_IN_FLIGHT: usize = 2;

/// Maximum time a statement may remain in `PENDING` (e.g. while a SQL
/// warehouse cold-starts) before timing out, independent of `statement_timeout`.
const PENDING_COLD_START_CAP: Duration = Duration::from_secs(10 * 60);

#[derive(Default)]
struct Track {
    id: Option<String>,
    /// The submit has ended, with or without an id.
    submitted: bool,
    /// The server is done with the statement, so there is nothing to cancel.
    finished: bool,
    /// Nobody waits for the statement any more.
    abandoned: bool,
    /// Somebody already took on cancelling it.
    claimed: bool,
}

/// What is known about a statement, shared by the run, the submit task and
/// Cancel.
#[derive(Default)]
pub(super) struct Tracker {
    track: parking_lot::Mutex<Track>,
    changed: Notify,
}

impl Tracker {
    /// Record the submit's outcome. Returns the id when the run was abandoned
    /// meanwhile and the caller must cancel the statement.
    fn submitted(&self, id: Option<String>) -> Option<String> {
        let to_cancel = {
            let mut track = self.track.lock();
            track.submitted = true;
            track.id = id;
            let mine = track.abandoned && !track.claimed && !track.finished;
            if mine {
                track.claimed = true;
            }
            mine.then(|| track.id.clone()).flatten()
        };
        self.changed.notify_waiters();
        to_cancel
    }

    fn finish(&self) {
        self.track.lock().finished = true;
    }

    /// Give the statement up. Returns the id to cancel now; without one the
    /// submit task cancels as soon as it learns the id.
    fn abandon(&self) -> Option<String> {
        let mut track = self.track.lock();
        track.abandoned = true;
        if track.finished || track.claimed || track.id.is_none() {
            return None;
        }
        track.claimed = true;
        track.id.clone()
    }

    /// Take on cancelling the statement. `false` when it is over already.
    pub(super) fn claim(&self) -> bool {
        let mut track = self.track.lock();
        track.abandoned = true;
        track.claimed = !track.finished;
        track.claimed
    }

    /// The statement's id, waiting for the submit to end. `None` hands the
    /// cancelling back to the submit task, or means there is no statement.
    async fn id(&self) -> Option<String> {
        let wait = async {
            loop {
                let changed = self.changed.notified();
                {
                    let track = self.track.lock();
                    if track.submitted {
                        return track.id.clone();
                    }
                }
                changed.await;
            }
        };
        if let Ok(id) = tokio::time::timeout(CANCEL_PATIENCE, wait).await {
            return id;
        }
        let mut track = self.track.lock();
        if track.id.is_none() {
            track.claimed = false;
        }
        track.id.clone()
    }
}

/// Cancels the statement unless [`Guard::finish`] ran first.
struct Guard {
    api: Api,
    tracker: Arc<Tracker>,
}

impl Guard {
    fn finish(&self) {
        self.tracker.finish();
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let Some(id) = self.tracker.abandon() else {
            return;
        };
        // Without a runtime the process is on its way out and nothing can be
        // sent any more.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let api = self.api.clone();
            runtime.spawn(async move {
                let _ = send_cancel(&api, &id).await;
            });
        }
    }
}

async fn send_cancel(api: &Api, id: &str) -> Result<(), CallError> {
    api.call(Verb::Post, &api::cancel_path(id), &[], Some(&json!({})))
        .await
        .map(drop)
}

/// What a cancel request achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Nothing was running.
    Idle,
    /// The server reports the statement as cancelled.
    ServerConfirmed { statement_id: String },
    /// The statement ended before the cancel reached it.
    FinishedFirst { statement_id: String },
    /// SQLLY stopped waiting, but the server did not confirm anything, so
    /// the statement may still run and be billed.
    ClientOnly {
        statement_id: Option<String>,
        reason: String,
    },
}

impl CancelOutcome {
    /// The Messages-tab text for the outcome.
    pub fn message(&self) -> Option<DisplayMessage> {
        let with_id = |key, text: String, id: &str| {
            Some(DisplayMessage::new(key, text).with_arg("statement", id))
        };
        match self {
            CancelOutcome::Idle => None,
            CancelOutcome::ServerConfirmed { statement_id } => with_id(
                "services.databricks.cancel.confirmed",
                format!("Cancelled: Databricks stopped statement {statement_id}."),
                statement_id,
            ),
            CancelOutcome::FinishedFirst { statement_id } => with_id(
                "services.databricks.cancel.finished_first",
                format!(
                    "Statement {statement_id} had already ended when the cancel arrived, so any change it made stands."
                ),
                statement_id,
            ),
            CancelOutcome::ClientOnly {
                statement_id,
                reason,
            } => {
                let statement = statement_id.as_deref().unwrap_or("?");
                Some(
                    DisplayMessage::new(
                        "services.databricks.cancel.not_confirmed",
                        format!(
                            "SQLLY stopped waiting, but Databricks did not confirm the cancel, so statement {statement} may still be running. Check Query History in Databricks. ({reason})"
                        ),
                    )
                    .with_arg("statement", statement)
                    .with_arg("reason", reason),
                )
            }
        }
    }
}

/// Cancel a statement [`Tracker::claim`]ed by the caller.
pub(super) async fn cancel(api: &Api, tracker: &Tracker) -> CancelOutcome {
    let Some(id) = tracker.id().await else {
        return CancelOutcome::ClientOnly {
            statement_id: None,
            reason: "the server has not said which statement it started".to_string(),
        };
    };
    let exchange = async {
        send_cancel(api, &id).await?;
        // The reply to a cancel is empty. Only the statement's state tells
        // whether it won the race against the statement's own end.
        let mut attempt = 0;
        loop {
            let reply = api.get(&api::statement_path(&id), &[]).await?;
            let state = api::parse_statement(&reply)
                .map_err(|e| CallError::Unusable(e.0))?
                .state;
            match state {
                State::Canceled => {
                    return Ok::<_, CallError>(CancelOutcome::ServerConfirmed {
                        statement_id: id.clone(),
                    });
                }
                state if state.is_finished() => {
                    return Ok(CancelOutcome::FinishedFirst {
                        statement_id: id.clone(),
                    });
                }
                _ => tokio::time::sleep(api::poll_delay(attempt)).await,
            }
            attempt += 1;
        }
    };
    match tokio::time::timeout(CANCEL_PATIENCE, exchange).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => CancelOutcome::ClientOnly {
            statement_id: Some(id),
            reason: CallError::detail(&error),
        },
        Err(_) => CancelOutcome::ClientOnly {
            statement_id: Some(id),
            reason: "no confirmation arrived in time".to_string(),
        },
    }
}

/// A statement the server finished, and the way to its rows.
pub(super) struct Finished {
    pub id: String,
    pub manifest: api::Manifest,
    api: Api,
    first: Chunk,
    /// Keeps the statement cancellable while its rows are read: a result the
    /// user stops reading should not hold the server either.
    guard: Guard,
}

/// Submit `sql` and wait for the server to finish it. Dropping the future at
/// any point cancels the statement on the server.
pub(super) async fn run(
    api: &Api,
    tracker: Arc<Tracker>,
    target: &Target,
    sql: &str,
    delivery: Delivery,
    limit: Option<Duration>,
) -> StudioResult<Finished> {
    run_with_pending_cap(
        api,
        tracker,
        target,
        sql,
        delivery,
        limit,
        PENDING_COLD_START_CAP,
    )
    .await
}

async fn run_with_pending_cap(
    api: &Api,
    tracker: Arc<Tracker>,
    target: &Target,
    sql: &str,
    delivery: Delivery,
    limit: Option<Duration>,
    pending_cap: Duration,
) -> StudioResult<Finished> {
    if sql.len() > api::MAX_STATEMENT_BYTES {
        return Err(StudioError::QueryExecutionMessage(DisplayMessage::new(
            "services.databricks.errors.statement_too_long",
            "This statement is larger than the 16 MB Databricks accepts. Split it up, or load the data from a file with COPY INTO.",
        )));
    }
    let guard = Guard {
        api: api.clone(),
        tracker: Arc::clone(&tracker),
    };
    let submitted_at = Instant::now();
    let mut statement =
        submit(api, &tracker, api::submit_body(target, sql, delivery, None)).await?;
    let Some(id) = statement.id.clone() else {
        return Err(unknown("the reply named no statement".to_string()));
    };
    // Do not start counting execution timeout while the warehouse is still
    // cold-starting in PENDING; start it once the statement begins RUNNING.
    let mut running_since: Option<Instant> =
        matches!(statement.state, State::Running).then(Instant::now);
    let mut attempt = 0;
    while !statement.state.is_finished() {
        match statement.state {
            State::Pending => {
                if submitted_at.elapsed() >= pending_cap {
                    return Err(StudioError::QueryTimeout(pending_cap));
                }
            }
            _ => {
                let running_started = *running_since.get_or_insert_with(Instant::now);
                if let Some(limit) = limit
                    && running_started.elapsed() >= limit
                {
                    return Err(StudioError::QueryTimeout(limit));
                }
            }
        }
        tokio::time::sleep(api::poll_delay(attempt)).await;
        attempt += 1;
        let reply = api
            .get(&api::statement_path(&id), &[])
            .await
            .map_err(|error| match error {
                CallError::NotSent(text) | CallError::Lost(text) => StudioError::QueryExecution(
                    format!("SQLLY lost contact with statement {id} and asked Databricks to cancel it: {text}"),
                ),
                other => other.into_studio(),
            })?;
        statement = api::parse_statement(&reply)?;
        if matches!(statement.state, State::Running) && running_since.is_none() {
            running_since = Some(Instant::now());
        }
    }
    match statement.state {
        State::Succeeded => Ok(Finished {
            id,
            manifest: statement.manifest,
            api: api.clone(),
            first: statement.chunk,
            guard,
        }),
        state => {
            guard.finish();
            Err(failure(&id, &state, statement.error))
        }
    }
}

/// Send the submit from a task of its own, so that its reply is read even
/// when the run is dropped meanwhile: only the reply says what to cancel.
async fn submit(
    api: &Api,
    tracker: &Arc<Tracker>,
    body: serde_json::Value,
) -> StudioResult<Statement> {
    let (task_api, task_tracker) = (api.clone(), Arc::clone(tracker));
    let task = tokio::spawn(async move {
        let outcome = task_api
            .call(Verb::Post, api::STATEMENTS, &[], Some(&body))
            .await;
        let outcome = match outcome {
            Ok(reply) => api::parse_statement(&reply).map_err(|Malformed(text)| unknown(text)),
            Err(error) => Err(submit_error(error)),
        };
        let id = outcome.as_ref().ok().and_then(|s| s.id.clone());
        if let Some(id) = task_tracker.submitted(id) {
            let _ = send_cancel(&task_api, &id).await;
        }
        outcome
    });
    task.await
        .unwrap_or_else(|e| Err(unknown(format!("the submit task failed: {e}"))))
}

/// A refused submit ran nothing. Any other failure leaves it open.
fn submit_error(error: CallError) -> StudioError {
    match error {
        CallError::Refused(refused) if refused.is_refusal() => {
            CallError::Refused(refused).into_studio()
        }
        CallError::NotSent(_) | CallError::Local(_) => error.into_studio(),
        other => unknown(other.detail()),
    }
}

fn unknown(detail: String) -> StudioError {
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            RUN_UNKNOWN_KEY,
            format!(
                "Databricks did not answer clearly, so this statement may or may not have run. SQLLY did not send it again. Check Query History in Databricks before you rerun it. ({detail})"
            ),
        )
        .with_arg("detail", detail),
    )
}

fn failure(id: &str, state: &State, error: Option<api::StatementError>) -> StudioError {
    match state {
        State::Canceled => StudioError::QueryExecutionMessage(
            DisplayMessage::new(
                "services.databricks.errors.cancelled_by_server",
                format!("Databricks cancelled statement {id} before it finished."),
            )
            .with_arg("statement", id),
        ),
        State::Closed => StudioError::QueryExecutionMessage(
            DisplayMessage::new(
                "services.databricks.errors.result_gone",
                format!(
                    "Statement {id} finished, but Databricks no longer keeps its result. Run it again to see the rows."
                ),
            )
            .with_arg("statement", id),
        ),
        State::Other(state) => StudioError::QueryExecution(format!(
            "Databricks reports statement {id} in the state {state}, which SQLLY does not know"
        )),
        _ => {
            let error = error.unwrap_or_default();
            let mut text = if error.message.is_empty() {
                format!("statement {id} failed and the server gave no reason")
            } else {
                error.message
            };
            if let Some(sql_state) = error.sql_state
                && !text.contains(&sql_state)
            {
                text.push_str(&format!(" SQLSTATE: {sql_state}"));
            }
            StudioError::QueryExecution(text)
        }
    }
}

/// One chunk's rows, in the form they arrived.
pub(super) enum ChunkRows {
    Text(Vec<TextRow>),
    Arrow(Bytes),
}

impl Finished {
    /// The statement is done with on both sides.
    pub(super) fn finish(&self) {
        self.guard.finish();
    }

    /// The result's chunks in order, the next one fetched ahead.
    pub(super) fn chunks(&mut self) -> BoxStream<'static, StudioResult<ChunkRows>> {
        let first = std::mem::take(&mut self.first);
        let count = self.manifest.chunk_count.unwrap_or_else(|| {
            let linked = first.links.iter().map(|l| l.chunk + 1).max().unwrap_or(0);
            linked.max(u64::from(first.rows.is_some()))
        });
        let mut links: HashMap<u64, Link> = first.links.into_iter().map(|l| (l.chunk, l)).collect();
        let first_index = first.index.unwrap_or(0);
        let mut inline = first.rows;
        let is_arrow = self.manifest.format.as_deref() != Some("JSON_ARRAY");
        let (api, id) = (self.api.clone(), self.id.clone());
        futures::stream::iter(0..count)
            .map(move |index| {
                let (api, id) = (api.clone(), id.clone());
                let link = links.remove(&index);
                let rows = (index == first_index).then(|| inline.take()).flatten();
                async move {
                    match rows {
                        Some(rows) => Ok(ChunkRows::Text(rows)),
                        None => fetch_chunk(&api, &id, index, link, is_arrow).await,
                    }
                }
            })
            .buffered(CHUNKS_IN_FLIGHT)
            .boxed()
    }
}

async fn fetch_chunk(
    api: &Api,
    id: &str,
    index: u64,
    link: Option<Link>,
    is_arrow: bool,
) -> StudioResult<ChunkRows> {
    let mut link = link.filter(|l| l.is_fresh(Utc::now(), LINK_MARGIN));
    let mut last_error = None;
    // Twice, because a link can run out or fail while it is used; a new one
    // for the same chunk costs nothing.
    for _ in 0..2 {
        let current = match link.take() {
            Some(link) => link,
            None => {
                let reply = api
                    .get(&api::chunk_path(id, index), &[])
                    .await
                    .map_err(CallError::into_studio)?;
                let chunk = api::parse_chunk_reply(&reply)?;
                if let Some(rows) = chunk.rows {
                    return Ok(ChunkRows::Text(rows));
                }
                chunk
                    .links
                    .into_iter()
                    .find(|l| l.chunk == index)
                    .ok_or_else(|| {
                        Malformed(format!(
                            "the server gave no address for result part {index}"
                        ))
                    })?
            }
        };
        match api.download(&current.url).await {
            Ok(body) if is_arrow => return Ok(ChunkRows::Arrow(body)),
            Ok(body) => {
                let rows = api::parse_rows(&api::parse_json(&body)?)?;
                return Ok(ChunkRows::Text(rows));
            }
            Err(error) => last_error = Some(error.detail()),
        }
    }
    Err(StudioError::QueryExecution(format!(
        "part {} of the result could not be downloaded, so the rows above are incomplete: {}",
        index + 1,
        last_error.unwrap_or_default()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> Option<String> {
        Some("s1".to_string())
    }

    #[test]
    fn an_abandoned_statement_is_cancelled_exactly_once() {
        // Dropped while running: the guard cancels.
        let tracker = Tracker::default();
        assert_eq!(tracker.submitted(id()), None);
        assert_eq!(tracker.abandon(), id());
        assert_eq!(tracker.abandon(), None);

        // Dropped before the reply: the submit task cancels.
        let tracker = Tracker::default();
        assert_eq!(tracker.abandon(), None);
        assert_eq!(tracker.submitted(id()), id());

        // Cancel pressed: neither of them does.
        let tracker = Tracker::default();
        assert!(tracker.claim());
        assert_eq!(tracker.abandon(), None);
        assert_eq!(tracker.submitted(id()), None);

        // Finished: nothing to cancel.
        let tracker = Tracker::default();
        tracker.submitted(id());
        tracker.finish();
        assert!(!tracker.claim());
        assert_eq!(tracker.abandon(), None);
    }

    #[tokio::test]
    async fn cancel_hands_back_a_statement_whose_id_never_came() {
        let tracker = Tracker::default();
        assert!(tracker.claim());
        assert_eq!(tracker.id().await, None);
        assert_eq!(tracker.submitted(id()), id());
    }

    #[test]
    fn only_a_refused_submit_counts_as_not_run() {
        let refused = |status| {
            submit_error(CallError::Refused(api::ApiError {
                status,
                ..api::ApiError::default()
            }))
        };
        let is_unknown = |error: StudioError| matches!(error, StudioError::QueryExecutionMessage(m) if m.key() == Some(RUN_UNKNOWN_KEY));
        for status in [400, 403, 404, 429] {
            assert!(!is_unknown(refused(status)), "{status}");
        }
        for status in [500, 502, 503, 504] {
            assert!(is_unknown(refused(status)), "{status}");
        }
        assert!(is_unknown(submit_error(CallError::Lost("x".into()))));
        assert!(!is_unknown(submit_error(CallError::NotSent("x".into()))));
    }

    #[test]
    fn a_failure_shows_the_servers_words() {
        let error = api::StatementError {
            code: Some("BAD_REQUEST".into()),
            message: "[TABLE_OR_VIEW_NOT_FOUND] no t; line 1 pos 14".into(),
            sql_state: Some("42P01".into()),
        };
        let text = failure("s1", &State::Failed, Some(error)).to_string();
        assert!(text.contains("line 1 pos 14 SQLSTATE: 42P01"), "{text}");
        let text = failure("s1", &State::Failed, None).to_string();
        assert!(text.contains("s1"), "{text}");
    }
}

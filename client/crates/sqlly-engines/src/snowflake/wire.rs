//! Sending requests, following one statement to its end, and cancelling it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE, USER_AGENT};
use serde_json::Value;
use sqlly_core::{AuthenticationType, ConnectionProfile, StudioError, StudioResult};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::decode::{InflateError, StatementReply, inflate, parse_partition};
use super::errors::{self, Reply, SentText, ServerError, classify};
use super::poll;
use super::request::{self, Submission, token_type};

/// Submits are asynchronous, so the server answers every request within a
/// minute; only the download of a result takes longer, and it keeps moving.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// The most one reply may hold, packed or unpacked.
pub(super) const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;

const CANCEL_DEADLINE: Duration = Duration::from_secs(5);

/// A run that was dropped has nobody waiting, so its cancel may take longer.
const ABANDONED_CANCEL_DEADLINE: Duration = Duration::from_secs(30);

const MAX_CACHED_HTTP_CLIENTS: usize = 16;

/// Supplies a fresh token after the server refused one. Implementations must
/// never open a browser: this runs in the background of a query.
#[async_trait]
pub trait TokenSource: Send + Sync {
    /// `rejected` is the token the server answered 401 to; a newer one that
    /// another caller already fetched may be returned at once.
    async fn refresh(&self, rejected: &str) -> StudioResult<String>;
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct HttpClientKey {
    base_url: String,
    connect_timeout: Duration,
    ca_file: Option<PathBuf>,
    /// The CA file's modification time, so an edited file is re-read.
    ca_modified: Option<SystemTime>,
}

type HttpClients = parking_lot::Mutex<HashMap<HttpClientKey, reqwest::Client>>;

fn http_clients() -> &'static HttpClients {
    static CLIENTS: std::sync::OnceLock<HttpClients> = std::sync::OnceLock::new();
    CLIENTS.get_or_init(HttpClients::default)
}

pub(super) fn http_client(
    profile: &ConnectionProfile,
    base_url: &str,
    loopback: bool,
) -> StudioResult<reqwest::Client> {
    let ca_file = profile.tls_ca_file.clone();
    let key = HttpClientKey {
        base_url: base_url.to_string(),
        connect_timeout: profile.timeout(),
        ca_modified: ca_file
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok()),
        ca_file,
    };
    if let Some(client) = http_clients().lock().get(&key) {
        return Ok(client.clone());
    }
    let tls = crate::pg::rustls_config(profile, sqlly_core::TlsMode::VerifyFull)?;
    let mut builder = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(key.connect_timeout)
        .read_timeout(READ_IDLE_TIMEOUT)
        // Following a redirect would hand the statement to another host.
        .redirect(reqwest::redirect::Policy::none());
    if loopback {
        builder = builder.no_proxy();
    }
    let client = builder
        .build()
        .map_err(|e| StudioError::Connection(format!("cannot build the HTTP client: {e}")))?;
    let mut clients = http_clients().lock();
    if clients.len() >= MAX_CACHED_HTTP_CLIENTS {
        clients.clear();
    }
    clients.insert(key, client.clone());
    Ok(client)
}

/// Why a request has no usable reply.
#[derive(Debug)]
pub(super) enum SendError {
    /// No connection was made, so the server has seen nothing.
    NotSent(String),
    /// The server may have acted on the request.
    Lost(String),
    TooLarge,
    /// The token was refused and could not be replaced.
    SignIn(StudioError),
}

/// Everything needed to talk to one account, shared by a client, its cancel
/// handle and its background tasks.
pub(super) struct Wire {
    pub http: reqwest::Client,
    pub base_url: String,
    pub profile: ConnectionProfile,
    pub token: parking_lot::Mutex<String>,
    pub source: Option<Arc<dyn TokenSource>>,
    /// Held while the token is replaced, so one refresh serves everyone.
    pub refreshing: tokio::sync::Mutex<()>,
}

impl Wire {
    fn token(&self) -> String {
        self.token.lock().clone()
    }

    /// Send one request, replacing a refused token once.
    async fn send(&self, path: &str, body: Option<&str>) -> Result<(u16, Vec<u8>), SendError> {
        let token = self.token();
        let reply = self.send_once(path, body, &token).await?;
        if reply.0 != 401 {
            return Ok(reply);
        }
        let Some(source) = &self.source else {
            return Ok(reply);
        };
        if !matches!(
            self.profile.authentication,
            AuthenticationType::Warehouse(_)
        ) {
            return Ok(reply);
        }
        let fresh = {
            let _one_at_a_time = self.refreshing.lock().await;
            let current = self.token();
            if current == token {
                let fresh = source.refresh(&token).await.map_err(SendError::SignIn)?;
                *self.token.lock() = fresh.clone();
                fresh
            } else {
                current
            }
        };
        self.send_once(path, body, &fresh).await
    }

    async fn send_once(
        &self,
        path: &str,
        body: Option<&str>,
        token: &str,
    ) -> Result<(u16, Vec<u8>), SendError> {
        let url = format!("{}{path}", self.base_url);
        let request = match body {
            Some(body) => self
                .http
                .post(url)
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_string()),
            None => self.http.get(url),
        };
        let response = request
            .bearer_auth(token)
            .header(
                "X-Snowflake-Authorization-Token-Type",
                token_type(&self.profile, token),
            )
            .header(ACCEPT, "application/json")
            .header(ACCEPT_ENCODING, "gzip")
            .header(USER_AGENT, concat!("SQLLY/", env!("CARGO_PKG_VERSION")))
            .send()
            .await
            .map_err(|e| {
                let text = describe(&e);
                if e.is_connect() || e.is_builder() {
                    SendError::NotSent(text)
                } else {
                    SendError::Lost(text)
                }
            })?;
        let status = response.status().as_u16();
        let stream = response.bytes_stream();
        tokio::pin!(stream);
        let mut packed = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| SendError::Lost(describe(&e)))?;
            if packed.len() + chunk.len() > MAX_BODY_BYTES {
                return Err(SendError::TooLarge);
            }
            packed.extend_from_slice(&chunk);
        }
        match inflate(&packed, MAX_BODY_BYTES) {
            Ok(plain) => Ok((status, plain.into_owned())),
            Err(InflateError::TooLarge) => Err(SendError::TooLarge),
            Err(InflateError::Corrupt(detail)) => Err(SendError::Lost(detail)),
        }
    }
}

/// The error with its cause, without the URL: it carries the request id,
/// which the caller reports itself.
fn describe(error: &reqwest::Error) -> String {
    let mut source = std::error::Error::source(error);
    let mut text = if error.is_timeout() {
        "timed out".to_string()
    } else if error.is_connect() {
        "cannot connect".to_string()
    } else {
        "the connection broke".to_string()
    };
    while let Some(inner) = source {
        text = format!("{text}: {inner}");
        source = inner.source();
    }
    text
}

/// How far one statement has come, as far as a cancel needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    Submitting,
    Running(String),
    Ended,
    /// The submit was given up without an answer.
    Unknown(String),
}

/// One submitted request, shared between the task that sends it, the loop
/// that waits for it and whoever cancels it.
pub(super) struct Run {
    request_id: String,
    stage: watch::Sender<Stage>,
    /// Set by whoever undertakes to cancel, so it happens once.
    claimed: AtomicBool,
}

impl Run {
    fn new(request_id: &str) -> Arc<Self> {
        Arc::new(Self {
            request_id: request_id.to_string(),
            stage: watch::Sender::new(Stage::Submitting),
            claimed: AtomicBool::new(false),
        })
    }

    pub(super) fn claim(&self) -> bool {
        !self.claimed.swap(true, Ordering::SeqCst)
    }

    fn set(&self, stage: Stage) {
        self.stage.send_replace(stage);
    }
}

/// What a cancel request achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Nothing was running.
    Idle,
    ServerConfirmed {
        request_id: String,
    },
    /// SQLLY stopped waiting, but the statement may still finish there.
    ClientOnly {
        request_id: String,
        reason: String,
    },
}

impl CancelOutcome {
    /// The Messages-tab text for the outcome.
    pub fn message(&self) -> Option<String> {
        match self {
            CancelOutcome::Idle => None,
            CancelOutcome::ServerConfirmed { request_id } => Some(format!(
                "Cancelled: Snowflake confirmed the cancellation of query {request_id}."
            )),
            CancelOutcome::ClientOnly { request_id, reason } => Some(format!(
                "Stopped: SQLLY stopped waiting, but Snowflake did not confirm the cancellation of {request_id}, so it may still finish there ({reason})."
            )),
        }
    }
}

/// Cancel `run` on the server, waiting for its handle if the submit is still
/// under way.
pub(super) async fn stop(wire: &Wire, run: &Run, deadline: Duration) -> CancelOutcome {
    let named = parking_lot::Mutex::new(run.request_id.clone());
    let work = async {
        let mut stages = run.stage.subscribe();
        let stage = match stages.wait_for(|s| *s != Stage::Submitting).await {
            Ok(stage) => stage.clone(),
            Err(_) => Stage::Unknown("the submit ended without an answer".to_string()),
        };
        let handle = match stage {
            Stage::Running(handle) => handle,
            Stage::Ended | Stage::Submitting => return Ok(false),
            Stage::Unknown(reason) => return Err(reason),
        };
        *named.lock() = handle.clone();
        let path = request::cancel_path(&handle).map_err(|e| e.to_string())?;
        let mut failures = 0;
        loop {
            let reason = match wire.send(&path, Some("{}")).await {
                Ok((200, _)) => return Ok(true),
                Ok((status, body)) => match classify(status, &body) {
                    Reply::Busy(text) | Reply::Transient(text) => text,
                    Reply::Failed(ServerError { message, .. }) | Reply::Unauthorized(message) => {
                        return Err(message);
                    }
                    Reply::Done(_) | Reply::Running { .. } => return Ok(true),
                },
                Err(SendError::NotSent(text) | SendError::Lost(text)) => text,
                Err(SendError::TooLarge) => "unreadable reply".to_string(),
                Err(SendError::SignIn(error)) => return Err(error.to_string()),
            };
            failures += 1;
            if failures >= poll::SUBMIT_ATTEMPTS {
                return Err(reason);
            }
            tokio::time::sleep(poll::retry_delay(failures, jitter())).await;
        }
    };
    let outcome = tokio::time::timeout(deadline, work).await;
    let request_id = named.lock().clone();
    match outcome {
        Ok(Ok(true)) => CancelOutcome::ServerConfirmed { request_id },
        Ok(Ok(false)) => CancelOutcome::Idle,
        Ok(Err(reason)) => CancelOutcome::ClientOnly { request_id, reason },
        Err(_) => CancelOutcome::ClientOnly {
            request_id,
            reason: "the cancel request timed out".to_string(),
        },
    }
}

pub(super) async fn stop_for_user(wire: &Wire, run: &Run) -> CancelOutcome {
    stop(wire, run, CANCEL_DEADLINE).await
}

/// Cancels the statement on the server when the run is dropped, times out or
/// fails before the server says it ended, so nothing keeps billing unseen.
struct Guard {
    wire: Arc<Wire>,
    run: Arc<Run>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if *self.run.stage.borrow() == Stage::Ended || !self.run.claim() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let wire = Arc::clone(&self.wire);
        let run = Arc::clone(&self.run);
        runtime.spawn(async move {
            let outcome = stop(&wire, &run, ABANDONED_CANCEL_DEADLINE).await;
            if let CancelOutcome::ClientOnly { request_id, reason } = outcome {
                tracing::warn!(%request_id, %reason, "abandoned Snowflake statement was not cancelled");
            }
        });
    }
}

fn jitter() -> u8 {
    uuid::Uuid::new_v4().as_bytes()[0]
}

/// The outcome of a submit: finished already, running, or refused.
enum Submitted {
    Done(Box<StatementReply>),
    Running(String),
    Failed(ServerError),
}

/// Send the submit until it is answered. A repeat carries the same request
/// id and `retry=true`, which makes the server return the first copy's
/// statement instead of running it twice.
async fn submit(
    wire: &Wire,
    submission: &Submission,
    run: &Run,
    cancel: &CancellationToken,
) -> StudioResult<Submitted> {
    // Whether any copy may have reached the server unanswered.
    let mut uncertain = false;
    let mut attempts = 0;
    loop {
        let path = submission.path(attempts > 0);
        let reply = wire.send(&path, Some(&submission.body)).await;
        attempts += 1;
        let detail = match reply {
            Ok((status, body)) => match classify(status, &body) {
                Reply::Done(reply) => {
                    run.set(Stage::Ended);
                    return Ok(Submitted::Done(reply));
                }
                Reply::Running {
                    handle: Some(handle),
                } => {
                    run.set(Stage::Running(handle.clone()));
                    return Ok(Submitted::Running(handle));
                }
                Reply::Failed(error) => {
                    run.set(Stage::Ended);
                    return Ok(Submitted::Failed(error));
                }
                Reply::Unauthorized(text) => {
                    run.set(if uncertain {
                        Stage::Unknown(text.clone())
                    } else {
                        Stage::Ended
                    });
                    return Err(if uncertain {
                        errors::run_unknown(&submission.request_id, &text)
                    } else {
                        errors::sign_in_refused(&text)
                    });
                }
                Reply::Running { handle: None } => {
                    uncertain = true;
                    "the reply names no statement".to_string()
                }
                Reply::Busy(text) => text,
                Reply::Transient(text) => {
                    uncertain = true;
                    text
                }
            },
            Err(SendError::NotSent(text)) => text,
            Err(SendError::Lost(text)) => {
                uncertain = true;
                text
            }
            Err(SendError::TooLarge) => {
                run.set(Stage::Ended);
                return Err(errors::too_large(MAX_BODY_BYTES));
            }
            Err(SendError::SignIn(error)) if !uncertain => {
                run.set(Stage::Ended);
                return Err(error);
            }
            Err(SendError::SignIn(error)) => {
                let text = error.to_string();
                run.set(Stage::Unknown(text.clone()));
                return Err(errors::run_unknown(&submission.request_id, &text));
            }
        };
        // After a cancel, another copy could start a statement that never
        // reached the server the first time.
        if attempts >= poll::SUBMIT_ATTEMPTS || cancel.is_cancelled() {
            if uncertain {
                run.set(Stage::Unknown(detail.clone()));
                return Err(errors::run_unknown(&submission.request_id, &detail));
            }
            run.set(Stage::Ended);
            return Err(StudioError::Connection(format!(
                "Snowflake did not accept the statement, and it did not run: {detail}"
            )));
        }
        let wait = poll::retry_delay(attempts, jitter());
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = tokio::time::sleep(wait) => {}
        }
        if cancel.is_cancelled() && !uncertain {
            run.set(Stage::Ended);
            return Err(StudioError::QueryCancelled);
        }
        if cancel.is_cancelled() {
            run.set(Stage::Unknown(detail.clone()));
            return Err(errors::run_unknown(&submission.request_id, &detail));
        }
    }
}

/// What one statement or batch is run with.
pub(super) struct Job<'a> {
    pub submission: Submission,
    /// The user's text and the part of it being sent, for error positions.
    pub source: &'a str,
    pub sent: &'a SentText,
    pub timeout: Option<Duration>,
}

impl Job<'_> {
    fn failure(&self, error: ServerError) -> StudioError {
        match self.timeout {
            Some(timeout) if error.status == 408 => StudioError::QueryTimeout(timeout),
            _ => error.into_studio(self.source, self.sent),
        }
    }
}

/// Run one request to its end and return the reply with its first rows.
/// `started` receives the run before anything is sent, so a cancel can always
/// find it.
pub(super) async fn complete(
    wire: &Arc<Wire>,
    job: &Job<'_>,
    cancel: &CancellationToken,
    started: impl FnOnce(Arc<Run>),
) -> StudioResult<StatementReply> {
    if cancel.is_cancelled() {
        return Err(StudioError::QueryCancelled);
    }
    let run = Run::new(&job.submission.request_id);
    started(Arc::clone(&run));
    let guard = Guard {
        wire: Arc::clone(wire),
        run: Arc::clone(&run),
    };
    // The submit is its own task: if this future is dropped, the answer with
    // the handle still arrives and the guard's cancel can use it.
    let submitting = tokio::spawn({
        let wire = Arc::clone(wire);
        let run = Arc::clone(&run);
        let submission = job.submission.clone();
        let cancel = cancel.clone();
        async move { submit(&wire, &submission, &run, &cancel).await }
    });
    let submitted = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(StudioError::QueryCancelled),
        joined = submitting => joined
            .map_err(|e| StudioError::QueryExecution(format!("the submit stopped: {e}")))??,
    };
    let reply = match submitted {
        Submitted::Done(reply) => *reply,
        Submitted::Failed(error) => return Err(job.failure(error)),
        Submitted::Running(handle) => {
            let reply = follow(wire, &handle, job, cancel, &run).await?;
            run.set(Stage::Ended);
            reply
        }
    };
    drop(guard);
    Ok(reply)
}

/// Ask for a running statement's state until it ends.
async fn follow(
    wire: &Wire,
    handle: &str,
    job: &Job<'_>,
    cancel: &CancellationToken,
    run: &Run,
) -> StudioResult<StatementReply> {
    let path = request::status_path(handle)?;
    let started = Instant::now();
    let mut asked = 0;
    let mut failures = 0;
    loop {
        let wait = if failures == 0 {
            poll::status_delay(asked, started.elapsed())
        } else {
            poll::retry_delay(failures, jitter())
        };
        let reply = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StudioError::QueryCancelled),
            reply = async {
                tokio::time::sleep(wait).await;
                wire.send(&path, None).await
            } => reply,
        };
        asked += 1;
        let detail = match reply {
            Ok((status, body)) => match classify(status, &body) {
                Reply::Done(mut reply) => {
                    reply
                        .statement_handle
                        .get_or_insert_with(|| handle.to_string());
                    return Ok(*reply);
                }
                Reply::Running { .. } | Reply::Busy(_) => {
                    failures = 0;
                    continue;
                }
                Reply::Transient(text) => text,
                Reply::Unauthorized(text) => return Err(errors::sign_in_refused(&text)),
                Reply::Failed(mut error) => {
                    // These two report the statement's own end. Any other
                    // refusal says nothing about it, so it is still cancelled.
                    if matches!(error.status, 408 | 422) {
                        run.set(Stage::Ended);
                    }
                    error.handle.get_or_insert_with(|| handle.to_string());
                    return Err(job.failure(error));
                }
            },
            Err(SendError::NotSent(text) | SendError::Lost(text)) => text,
            Err(SendError::TooLarge) => {
                run.set(Stage::Ended);
                return Err(errors::too_large(MAX_BODY_BYTES));
            }
            Err(SendError::SignIn(error)) => return Err(error),
        };
        failures += 1;
        if failures >= poll::FETCH_ATTEMPTS {
            return Err(errors::contact_lost(handle, &detail));
        }
    }
}

/// The result of one statement of a finished batch.
pub(super) async fn child(
    wire: &Wire,
    handle: &str,
    job: &Job<'_>,
    cancel: &CancellationToken,
) -> StudioResult<StatementReply> {
    let path = request::status_path(handle)?;
    let body = fetch(wire, &path, job, cancel, |body| {
        serde_json::from_slice::<StatementReply>(body).map_err(|e| e.to_string())
    })
    .await?;
    Ok(StatementReply {
        statement_handle: Some(handle.to_string()),
        ..body
    })
}

pub(super) async fn partition(
    wire: &Wire,
    handle: &str,
    index: usize,
    job: &Job<'_>,
    cancel: &CancellationToken,
) -> StudioResult<Vec<Vec<Value>>> {
    let path = request::partition_path(handle, index)?;
    fetch(wire, &path, job, cancel, parse_partition).await
}

/// Download part of a finished result. Asking again is free of side effects,
/// so a broken download is repeated.
async fn fetch<T>(
    wire: &Wire,
    path: &str,
    job: &Job<'_>,
    cancel: &CancellationToken,
    parse: impl Fn(&[u8]) -> Result<T, String>,
) -> StudioResult<T> {
    let mut failures = 0;
    loop {
        let reply = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StudioError::QueryCancelled),
            reply = wire.send(path, None) => reply,
        };
        let detail = match reply {
            Ok((200, body)) => match parse(&body) {
                Ok(parsed) => return Ok(parsed),
                Err(text) => text,
            },
            Ok((status, body)) => match classify(status, &body) {
                Reply::Unauthorized(text) => return Err(errors::sign_in_refused(&text)),
                Reply::Failed(error) => return Err(job.failure(error)),
                Reply::Busy(text) | Reply::Transient(text) => text,
                Reply::Done(_) | Reply::Running { .. } => "the result is not ready".to_string(),
            },
            Err(SendError::NotSent(text) | SendError::Lost(text)) => text,
            Err(SendError::TooLarge) => return Err(errors::too_large(MAX_BODY_BYTES)),
            Err(SendError::SignIn(error)) => return Err(error),
        };
        failures += 1;
        if failures >= poll::FETCH_ATTEMPTS {
            return Err(errors::unreadable(&detail));
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(StudioError::QueryCancelled),
            _ = tokio::time::sleep(poll::retry_delay(failures, jitter())) => {}
        }
    }
}

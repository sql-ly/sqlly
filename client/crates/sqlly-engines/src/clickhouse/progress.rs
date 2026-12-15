//! Live query progress for the ClickHouse driver: typed snapshots of a
//! running statement (elapsed, rows/bytes read and written, memory usage,
//! and approximate totals when the server knows them) delivered both as
//! [`sqlly_core::EventPayload::ServerStatistics`] on the [`EventBus`] and,
//! when requested, on a bounded [`progress_channel`].
//!
//! Transport, and why: ClickHouse can report progress through
//! `X-ClickHouse-Progress` headers (`send_progress_in_http_headers=1`), but
//! through HTTP/1.1 streaming only the pre-body header block is visible — the
//! server stops adding headers once the first body byte is out. The reliable
//! live picture is polling `system.processes` for the running `query_id` with
//! `log_queries=0` and the `/* sqlly:health */` prefix (so polls never
//! pollute `system.query_log`) and without `?database=…` (so a dropped or
//! restricted default database never breaks telemetry). At statement end, the
//! driver stops the per-statement watcher and merges `X-ClickHouse-Progress`
//! and `X-ClickHouse-Summary` monotonically (`max` against the live
//! high-water marks) so stale pre-body headers never regress live counters
//! and `INSERT` statements with `read_rows == 0` still preserve
//! `written_rows > 0`.

use std::sync::Arc;
use std::time::Duration;

use sqlly_core::{EventBus, EventPayload, ServerStatistics, SessionId};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Initial interval before the watcher's first `system.processes` poll.
pub const PROGRESS_POLL_INTERVAL: Duration = Duration::from_millis(350);

/// Maximum backoff interval between `system.processes` polls on long queries.
pub const PROGRESS_POLL_MAX_INTERVAL: Duration = Duration::from_millis(1000);

/// Step added per poll as the watcher backs off from 350 ms toward 1000 ms.
const PROGRESS_POLL_BACKOFF_STEP: Duration = Duration::from_millis(100);

/// Maximum concurrent progress watchers per [`super::ClickHouseClient`].
pub const MAX_CONCURRENT_WATCHERS: usize = 2;

/// The longest a single poll request may take. Polls are best-effort
/// telemetry: a slow or refused poll must never hold up progress for long.
const POLL_TIMEOUT: Duration = Duration::from_secs(5);

/// One typed snapshot of a running statement.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryProgress {
    /// Server-measured runtime in milliseconds (`elapsed` in
    /// `system.processes`, `elapsed_ns` in the progress/summary headers).
    pub elapsed_ms: u64,
    /// Rows the query has read so far.
    pub read_rows: u64,
    /// Bytes (uncompressed, as the server counts them) read so far.
    pub read_bytes: u64,
    /// Rows the query has written so far.
    pub written_rows: u64,
    /// Bytes the query has written so far.
    pub written_bytes: u64,
    /// Peak/current memory usage in bytes reported by the server.
    pub memory_usage: u64,
    /// The server's best knowledge of the rows the query will process:
    /// `total_rows_approx` from `system.processes`, or the progress
    /// header's `total_rows_to_read`. `None` when the server does not know.
    pub total_rows: Option<u64>,
    /// Byte total from a progress header (`total_bytes`), when present.
    /// Servers rarely report a byte total, so this is usually `None`.
    pub total_bytes: Option<u64>,
}

/// Error returned when the progress consumer dropped its receiver; the
/// watcher treats it as "stop sampling".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressChannelClosed;

impl std::fmt::Display for ProgressChannelClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("progress channel consumer was dropped")
    }
}

impl std::error::Error for ProgressChannelClosed {}

/// The bounded producer half of a progress channel. Sending applies
/// backpressure (the watcher simply pauses sampling) so the buffer can
/// never grow without bound, exactly like the row channel.
#[derive(Clone)]
pub struct QueryProgressSender {
    tx: tokio::sync::mpsc::Sender<QueryProgress>,
}

/// The consumer half of a progress channel.
pub struct QueryProgressReceiver {
    rx: tokio::sync::mpsc::Receiver<QueryProgress>,
}

/// A bounded progress channel. `capacity` is the number of snapshots the
/// buffer holds before the watcher's next send waits; it must be >= 1.
pub fn progress_channel(capacity: usize) -> (QueryProgressSender, QueryProgressReceiver) {
    let (tx, rx) = tokio::sync::mpsc::channel(capacity.max(1));
    (QueryProgressSender { tx }, QueryProgressReceiver { rx })
}

impl QueryProgressSender {
    /// Publish one snapshot. Waits while the buffer is full — bounded
    /// backpressure, no dropped samples, no unbounded buffering.
    pub async fn send(&self, progress: QueryProgress) -> Result<(), ProgressChannelClosed> {
        self.tx
            .send(progress)
            .await
            .map_err(|_| ProgressChannelClosed)
    }

    /// Attempt to enqueue one snapshot without waiting.
    pub fn try_send(
        &self,
        progress: QueryProgress,
    ) -> Result<(), tokio::sync::mpsc::error::TrySendError<QueryProgress>> {
        self.tx.try_send(progress)
    }
}

impl QueryProgressReceiver {
    /// The next snapshot, or `None` once every sender is gone.
    pub async fn recv(&mut self) -> Option<QueryProgress> {
        self.rx.recv().await
    }
}

/// Internal sample carrying floating-point millisecond elapsed time alongside
/// integer counters so `ServerStatistics::server_duration_ms` preserves
/// sub-millisecond precision.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct PollSample {
    pub elapsed_ms: f64,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub total_rows: Option<u64>,
    pub written_rows: u64,
    pub written_bytes: u64,
    pub memory_usage: u64,
}

impl PollSample {
    fn to_query_progress(self) -> QueryProgress {
        QueryProgress {
            elapsed_ms: self.elapsed_ms.max(0.0).round() as u64,
            read_rows: self.read_rows,
            read_bytes: self.read_bytes,
            written_rows: self.written_rows,
            written_bytes: self.written_bytes,
            memory_usage: self.memory_usage,
            total_rows: self.total_rows,
            total_bytes: None,
        }
    }
}

/// The polling SQL for one running query: prefixed with `/* sqlly:health */`
/// (paired with `log_queries=0` on the HTTP request) so SQLly never pollutes
/// `system.query_log`.
pub fn processes_poll_sql(query_id: &str) -> String {
    let escaped = query_id.replace('\\', "\\\\").replace('\'', "\\'");
    format!(
        "/* sqlly:health */ SELECT elapsed, read_rows, read_bytes, total_rows_approx, \
         written_rows, written_bytes, memory_usage \
         FROM system.processes WHERE query_id = '{escaped}' FORMAT TSV"
    )
}

fn parse_non_negative_u64(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if let Ok(u) = trimmed.parse::<u64>() {
        return Some(u);
    }
    // `memory_usage` in ClickHouse `system.processes` is `Int64` and can
    // transiently dip below zero when per-thread deltas settle.
    trimmed.parse::<i64>().ok().map(|i| i.max(0) as u64)
}

pub(crate) fn parse_poll_sample(body: &str) -> Option<PollSample> {
    let line = body.lines().next()?;
    let mut fields = line.split('\t');
    let elapsed_secs = fields.next()?.trim().parse::<f64>().ok()?;
    let read_rows = fields.next()?.trim().parse::<u64>().ok()?;
    let read_bytes = fields.next()?.trim().parse::<u64>().ok()?;
    let total_rows = fields
        .next()
        .and_then(|f| f.trim().parse::<u64>().ok())
        .filter(|t| *t > 0);
    let written_rows = fields
        .next()
        .and_then(|f| f.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let written_bytes = fields
        .next()
        .and_then(|f| f.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let memory_usage = fields.next().and_then(parse_non_negative_u64).unwrap_or(0);
    let elapsed_ms = if elapsed_secs.is_finite() {
        (elapsed_secs * 1000.0).max(0.0)
    } else {
        0.0
    };
    Some(PollSample {
        elapsed_ms,
        read_rows,
        read_bytes,
        total_rows,
        written_rows,
        written_bytes,
        memory_usage,
    })
}

/// Parse one poll reply (`elapsed` in seconds, `read_rows`, `read_bytes`,
/// `total_rows_approx`, `written_rows`, `written_bytes`, `memory_usage` as a
/// TSV line). `None` when the query is no longer running or the server
/// answered nothing usable. A zero `total_rows_approx` means unknown.
pub fn parse_poll_reply(body: &str) -> Option<QueryProgress> {
    parse_poll_sample(body).map(PollSample::to_query_progress)
}

/// Parse one `X-ClickHouse-Progress` or `X-ClickHouse-Summary` header value.
/// ClickHouse writes the counts as JSON (64-bit values quoted as strings, zero
/// values omitted in minimal mode); older builds wrote plain `key=value` pairs.
/// `None` when the value carries no readable row or byte counts.
pub fn parse_progress_header(value: &str) -> Option<QueryProgress> {
    let counts = parse_header_counts(value)?;
    progress_from_counts(&counts)
}

/// Monotonically merge several `X-ClickHouse-Progress` header values.
pub fn progress_from_headers<'a, I: Iterator<Item = &'a str>>(values: I) -> Option<QueryProgress> {
    let mut merged: Option<QueryProgress> = None;
    for raw in values {
        let Some(p) = parse_progress_header(raw) else {
            continue;
        };
        merged = Some(match merged {
            None => p,
            Some(prev) => QueryProgress {
                elapsed_ms: prev.elapsed_ms.max(p.elapsed_ms),
                read_rows: prev.read_rows.max(p.read_rows),
                read_bytes: prev.read_bytes.max(p.read_bytes),
                written_rows: prev.written_rows.max(p.written_rows),
                written_bytes: prev.written_bytes.max(p.written_bytes),
                memory_usage: prev.memory_usage.max(p.memory_usage),
                total_rows: max_opt(prev.total_rows, p.total_rows),
                total_bytes: max_opt(prev.total_bytes, p.total_bytes),
            },
        });
    }
    merged
}

type Counts = Vec<(&'static str, u64)>;

fn parse_header_counts(value: &str) -> Option<Counts> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') {
        parse_progress_json(trimmed)
    } else {
        parse_progress_pairs(trimmed)
    }
}

fn parse_progress_json(value: &str) -> Option<Counts> {
    let json: serde_json::Value = serde_json::from_str(value).ok()?;
    let object = json.as_object()?;
    let mut counts = Counts::new();
    for (key, entry) in object {
        let parsed = match entry {
            serde_json::Value::String(s) => parse_non_negative_u64(s),
            serde_json::Value::Number(n) => {
                n.as_u64().or_else(|| n.as_i64().map(|i| i.max(0) as u64))
            }
            _ => None,
        };
        if let Some(number) = parsed
            && let Some(name) = progress_key(key)
        {
            counts.push((name, number));
        }
    }
    Some(counts)
}

fn parse_progress_pairs(value: &str) -> Option<Counts> {
    let normalized: String = value
        .chars()
        .map(|c| if c == ';' || c == ',' { ' ' } else { c })
        .collect();
    let mut tokens = normalized.split_whitespace().peekable();
    let mut counts = Counts::new();
    while let Some(token) = tokens.next() {
        let (key, raw) = if let Some((key, raw)) = token.split_once('=') {
            (key, raw)
        } else if let Some((key, raw)) = token.split_once(':') {
            if raw.is_empty() {
                match tokens.peek().copied() {
                    Some(next) => {
                        tokens.next();
                        (key, next)
                    }
                    None => continue,
                }
            } else {
                (key, raw)
            }
        } else {
            continue;
        };
        let Some(number) = parse_non_negative_u64(raw.trim().trim_matches('"')) else {
            continue;
        };
        if let Some(name) = progress_key(key.trim()) {
            counts.push((name, number));
        }
    }
    if counts.is_empty() {
        None
    } else {
        Some(counts)
    }
}

fn progress_key(key: &str) -> Option<&'static str> {
    match key {
        "read_rows" => Some("read_rows"),
        "read_bytes" => Some("read_bytes"),
        "written_rows" => Some("written_rows"),
        "written_bytes" => Some("written_bytes"),
        "memory_usage" => Some("memory_usage"),
        "result_rows" => Some("result_rows"),
        "result_bytes" => Some("result_bytes"),
        "total_rows_to_read" | "total_rows" => Some("total_rows"),
        "total_bytes" | "total_bytes_to_read" => Some("total_bytes"),
        "elapsed_ns" => Some("elapsed_ns"),
        _ => None,
    }
}

fn progress_from_counts(counts: &Counts) -> Option<QueryProgress> {
    let mut progress = QueryProgress::default();
    for (key, value) in counts {
        match *key {
            "read_rows" => progress.read_rows = *value,
            "read_bytes" => progress.read_bytes = *value,
            "written_rows" => progress.written_rows = *value,
            "written_bytes" => progress.written_bytes = *value,
            "memory_usage" => progress.memory_usage = *value,
            "total_rows" => progress.total_rows = Some(*value).filter(|t| *t > 0),
            "total_bytes" => progress.total_bytes = Some(*value).filter(|t| *t > 0),
            "elapsed_ns" => progress.elapsed_ms = *value / 1_000_000,
            _ => {}
        }
    }
    if progress.read_rows == 0
        && progress.read_bytes == 0
        && progress.written_rows == 0
        && progress.written_bytes == 0
    {
        return None;
    }
    Some(progress)
}

fn max_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) => Some(x),
        (None, Some(y)) => Some(y),
        (None, None) => None,
    }
}

/// Per-statement monotonic high-water marks shared between the live
/// `system.processes` watcher and final HTTP header merging.
#[derive(Debug, Clone)]
pub(crate) struct StatementProgressTracker {
    query_id: String,
    has_elapsed: bool,
    max_elapsed_ms: f64,
    max_read_rows: u64,
    max_read_bytes: u64,
    max_written_rows: u64,
    max_written_bytes: u64,
    max_memory_bytes: u64,
    max_total_rows: Option<u64>,
    max_total_bytes: Option<u64>,
    result_rows: Option<u64>,
    result_bytes: Option<u64>,
    saw_activity: bool,
}

impl StatementProgressTracker {
    pub(crate) fn new(query_id: String) -> Self {
        Self {
            query_id,
            has_elapsed: false,
            max_elapsed_ms: 0.0,
            max_read_rows: 0,
            max_read_bytes: 0,
            max_written_rows: 0,
            max_written_bytes: 0,
            max_memory_bytes: 0,
            max_total_rows: None,
            max_total_bytes: None,
            result_rows: None,
            result_bytes: None,
            saw_activity: false,
        }
    }

    pub(crate) fn observe_poll(&mut self, sample: PollSample) {
        self.has_elapsed = true;
        self.max_elapsed_ms = self.max_elapsed_ms.max(sample.elapsed_ms);
        self.max_read_rows = self.max_read_rows.max(sample.read_rows);
        self.max_read_bytes = self.max_read_bytes.max(sample.read_bytes);
        self.max_written_rows = self.max_written_rows.max(sample.written_rows);
        self.max_written_bytes = self.max_written_bytes.max(sample.written_bytes);
        self.max_memory_bytes = self.max_memory_bytes.max(sample.memory_usage);
        self.max_total_rows = max_opt(self.max_total_rows, sample.total_rows);
        self.saw_activity = true;
    }

    /// Merge one `X-ClickHouse-Progress` or `X-ClickHouse-Summary` header
    /// monotonically into the statement's high-water marks.
    pub(crate) fn observe_header(&mut self, raw: &str) {
        let Some(counts) = parse_header_counts(raw) else {
            return;
        };
        for (key, value) in counts {
            match key {
                "read_rows" => {
                    self.max_read_rows = self.max_read_rows.max(value);
                    if value > 0 {
                        self.saw_activity = true;
                    }
                }
                "read_bytes" => {
                    self.max_read_bytes = self.max_read_bytes.max(value);
                    if value > 0 {
                        self.saw_activity = true;
                    }
                }
                "written_rows" => {
                    self.max_written_rows = self.max_written_rows.max(value);
                    if value > 0 {
                        self.saw_activity = true;
                    }
                }
                "written_bytes" => {
                    self.max_written_bytes = self.max_written_bytes.max(value);
                    if value > 0 {
                        self.saw_activity = true;
                    }
                }
                "memory_usage" => {
                    self.max_memory_bytes = self.max_memory_bytes.max(value);
                }
                "total_rows" => {
                    self.max_total_rows =
                        max_opt(self.max_total_rows, Some(value).filter(|t| *t > 0));
                }
                "total_bytes" => {
                    self.max_total_bytes =
                        max_opt(self.max_total_bytes, Some(value).filter(|t| *t > 0));
                }
                "result_rows" => {
                    self.result_rows = max_opt(self.result_rows, Some(value));
                }
                "result_bytes" => {
                    self.result_bytes = max_opt(self.result_bytes, Some(value));
                }
                "elapsed_ns" => {
                    self.has_elapsed = true;
                    self.max_elapsed_ms = self.max_elapsed_ms.max((value as f64) / 1_000_000.0);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn has_progress_counts(&self) -> bool {
        self.saw_activity
            || self.max_read_rows > 0
            || self.max_read_bytes > 0
            || self.max_written_rows > 0
            || self.max_written_bytes > 0
    }

    pub(crate) fn written_rows(&self) -> u64 {
        self.max_written_rows
    }

    pub(crate) fn to_query_progress(&self) -> QueryProgress {
        QueryProgress {
            elapsed_ms: self.max_elapsed_ms.max(0.0) as u64,
            read_rows: self.max_read_rows,
            read_bytes: self.max_read_bytes,
            written_rows: self.max_written_rows,
            written_bytes: self.max_written_bytes,
            memory_usage: self.max_memory_bytes,
            total_rows: self.max_total_rows,
            total_bytes: self.max_total_bytes,
        }
    }

    pub(crate) fn to_server_statistics(
        &self,
        live: bool,
        client_duration_ms: Option<f64>,
    ) -> ServerStatistics {
        let raw_json = serde_json::json!({
            "source": "clickhouse",
            "live": live,
            "query_id": self.query_id,
            "read_rows": self.max_read_rows,
            "read_bytes": self.max_read_bytes,
            "written_rows": self.max_written_rows,
            "written_bytes": self.max_written_bytes,
            "total_rows_approx": self.max_total_rows,
            "memory_usage": self.max_memory_bytes,
        })
        .to_string();

        ServerStatistics {
            request_id: Some(self.query_id.clone()),
            server_duration_ms: self.has_elapsed.then_some(self.max_elapsed_ms),
            peak_memory_bytes: Some(self.max_memory_bytes),
            rows_scanned: Some(self.max_read_rows),
            rows_total: self.max_total_rows,
            bytes_scanned: Some(self.max_read_bytes),
            rows_written: Some(self.max_written_rows),
            bytes_written: Some(self.max_written_bytes),
            result_rows: self.result_rows,
            result_bytes: self.result_bytes,
            client_duration_ms,
            raw_json,
            ..ServerStatistics::default()
        }
    }
}

/// Standalone target for `system.processes` polls. Carries neither
/// `session_id` (a session runs one query at a time) nor `database` (so a
/// missing or restricted default database never breaks polling).
#[derive(Clone)]
pub(crate) struct ProgressProbe {
    http: reqwest::Client,
    base_url: String,
    user: String,
    password: String,
}

impl ProgressProbe {
    pub(crate) fn new(
        http: reqwest::Client,
        base_url: String,
        user: String,
        password: String,
    ) -> Self {
        Self {
            http,
            base_url,
            user,
            password,
        }
    }
}

#[derive(Debug, PartialEq)]
enum PollOutcome {
    Sample(PollSample),
    AccessDenied,
    Unavailable,
}

pub(crate) fn is_access_denied_response(status: u16, body: &str) -> bool {
    status == 401
        || status == 403
        || body.contains("Code: 497")
        || body.contains("Code: 516")
        || body.contains("ACCESS_DENIED")
        || body.contains("AUTHENTICATION_FAILED")
}

async fn send_poll(
    probe: &ProgressProbe,
    query_id: &str,
    with_log_queries_zero: bool,
) -> Result<reqwest::Response, reqwest::Error> {
    let poll_query_id = uuid::Uuid::new_v4().to_string();
    let mut request = probe
        .http
        .post(&probe.base_url)
        .header("X-ClickHouse-User", &probe.user)
        .header("X-ClickHouse-Key", &probe.password)
        .query(&[("query_id", poll_query_id.as_str())])
        .body(processes_poll_sql(query_id))
        .timeout(POLL_TIMEOUT);
    if with_log_queries_zero {
        request = request.query(&[("log_queries", "0")]);
    }
    request.send().await
}

async fn poll_once(probe: &ProgressProbe, query_id: &str) -> PollOutcome {
    let Ok(response) = send_poll(probe, query_id, true).await else {
        return PollOutcome::Unavailable;
    };
    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        return PollOutcome::AccessDenied;
    }
    let Ok(body) = response.text().await else {
        return PollOutcome::Unavailable;
    };
    if status != 200 {
        if body.contains("Code: 164") || body.contains("(READONLY)") {
            let Ok(retry) = send_poll(probe, query_id, false).await else {
                return PollOutcome::Unavailable;
            };
            let retry_status = retry.status().as_u16();
            if retry_status == 401 || retry_status == 403 {
                return PollOutcome::AccessDenied;
            }
            let Ok(retry_body) = retry.text().await else {
                return PollOutcome::Unavailable;
            };
            if retry_status != 200 {
                return if is_access_denied_response(retry_status, &retry_body) {
                    PollOutcome::AccessDenied
                } else {
                    PollOutcome::Unavailable
                };
            }
            return match parse_poll_sample(&retry_body) {
                Some(sample) => PollOutcome::Sample(sample),
                None => PollOutcome::Unavailable,
            };
        }
        return if is_access_denied_response(status, &body) {
            PollOutcome::AccessDenied
        } else {
            PollOutcome::Unavailable
        };
    }
    match parse_poll_sample(&body) {
        Some(sample) => PollOutcome::Sample(sample),
        None => PollOutcome::Unavailable,
    }
}

/// Per-statement `system.processes` watcher. Explicitly stopped and joined
/// before emitting the statement's final `ServerStatistics`, and aborted on
/// drop if the statement exits early via `?` or cancellation.
pub(crate) struct StatementWatcher {
    cancel: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl StatementWatcher {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn(
        probe: ProgressProbe,
        permits: Arc<Semaphore>,
        query_id: String,
        tracker: Arc<parking_lot::Mutex<StatementProgressTracker>>,
        events: EventBus,
        session_id: SessionId,
        progress_tx: Option<QueryProgressSender>,
        parent_cancel: &CancellationToken,
    ) -> Self {
        let cancel = parent_cancel.child_token();
        let watcher_cancel = cancel.clone();
        let handle = tokio::spawn(run_statement_watcher(
            probe,
            permits,
            query_id,
            tracker,
            events,
            session_id,
            progress_tx,
            watcher_cancel,
        ));
        Self {
            cancel,
            handle: Some(handle),
        }
    }

    pub(crate) async fn stop_and_join(mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for StatementWatcher {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_statement_watcher(
    probe: ProgressProbe,
    permits: Arc<Semaphore>,
    query_id: String,
    tracker: Arc<parking_lot::Mutex<StatementProgressTracker>>,
    events: EventBus,
    session_id: SessionId,
    mut progress_tx: Option<QueryProgressSender>,
    cancel: CancellationToken,
) {
    let _permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        permit = permits.acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return,
        },
    };

    let mut interval = PROGRESS_POLL_INTERVAL;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(interval) => {}
        }
        interval = (interval + PROGRESS_POLL_BACKOFF_STEP).min(PROGRESS_POLL_MAX_INTERVAL);

        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            outcome = poll_once(&probe, &query_id) => outcome,
        };

        match outcome {
            PollOutcome::AccessDenied => return,
            PollOutcome::Unavailable => {}
            PollOutcome::Sample(sample) => {
                if cancel.is_cancelled() {
                    return;
                }
                let (statistics, snapshot) = {
                    let mut guard = tracker.lock();
                    guard.observe_poll(sample);
                    (
                        guard.to_server_statistics(true, None),
                        guard.to_query_progress(),
                    )
                };
                let _ = events.publish(EventPayload::ServerStatistics {
                    session_id: session_id.clone(),
                    statistics,
                });
                if let Some(tx) = &progress_tx {
                    let sent = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        res = tx.send(snapshot) => res,
                    };
                    if sent.is_err() {
                        progress_tx = None;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_json_header() {
        let progress = parse_progress_header(
            "{\"read_rows\":\"261636\",\"read_bytes\":\"2093088\",\
             \"written_rows\":\"12\",\"written_bytes\":\"96\",\
             \"total_rows_to_read\":\"1000000\",\"elapsed_ns\":\"14050417\",\
             \"memory_usage\":\"22205975\"}",
        )
        .expect("documented shape parses");
        assert_eq!(progress.read_rows, 261_636);
        assert_eq!(progress.read_bytes, 2_093_088);
        assert_eq!(progress.written_rows, 12);
        assert_eq!(progress.written_bytes, 96);
        assert_eq!(progress.memory_usage, 22_205_975);
        assert_eq!(progress.total_rows, Some(1_000_000));
        assert_eq!(progress.total_bytes, None);
        assert_eq!(progress.elapsed_ms, 14);
    }

    #[test]
    fn write_only_header_with_zero_read_rows_is_preserved() {
        let progress = parse_progress_header(
            "{\"read_rows\":\"0\",\"read_bytes\":\"0\",\"written_rows\":\"500\",\"written_bytes\":\"4000\",\"elapsed_ns\":\"5000000\"}",
        )
        .expect("INSERT summary with zero read_rows still parses");
        assert_eq!(progress.read_rows, 0);
        assert_eq!(progress.written_rows, 500);
        assert_eq!(progress.written_bytes, 4000);
        assert_eq!(progress.elapsed_ms, 5);
    }

    #[test]
    fn parses_legacy_key_value_pairs() {
        let progress = parse_progress_header(
            "read_rows=88089, read_bytes=1884341; total_rows=122925998080; elapsed_ns=2500000",
        )
        .expect("key=value shape parses");
        assert_eq!(progress.read_rows, 88_089);
        assert_eq!(progress.read_bytes, 1_884_341);
        assert_eq!(progress.total_rows, Some(122_925_998_080));
        assert_eq!(progress.elapsed_ms, 2);
        let colon = parse_progress_header("read_rows: \"6\"; read_bytes: \"48\"").unwrap();
        assert_eq!(colon.read_rows, 6);
        assert_eq!(colon.read_bytes, 48);
        assert_eq!(colon.total_rows, None);
    }

    #[test]
    fn missing_totals_stay_none_and_zero_rows_parse() {
        let progress =
            parse_progress_header("{\"read_rows\":\"42\",\"read_bytes\":\"336\"}").unwrap();
        assert_eq!(progress.read_rows, 42);
        assert_eq!(progress.total_rows, None);
        assert_eq!(progress.total_bytes, None);
        let legacy = parse_progress_header("total_rows=7, read_rows=7").unwrap();
        assert_eq!(legacy.total_rows, Some(7));
        let numbers =
            parse_progress_header("{\"read_rows\": 9, \"read_bytes\": 72, \"total_rows\": 0}")
                .unwrap();
        assert_eq!(numbers.read_rows, 9);
        assert_eq!(numbers.total_rows, None, "a zero total means unknown");
    }

    #[test]
    fn unusable_headers_return_none() {
        assert_eq!(parse_progress_header(""), None);
        assert_eq!(parse_progress_header("   "), None);
        assert_eq!(parse_progress_header("{not json"), None);
        assert_eq!(parse_progress_header("{\"memory_usage\":\"10\"}"), None);
        assert_eq!(parse_progress_header("elapsed_ns=1000000"), None);
        assert_eq!(parse_progress_header("garbage words only"), None);
    }

    #[test]
    fn multiple_header_values_merge_monotonically() {
        let values = [
            "{\"read_rows\":\"200\",\"read_bytes\":\"1600\",\"total_rows_to_read\":\"1000\"}",
            "{\"read_rows\":\"50\",\"read_bytes\":\"400\",\"written_rows\":\"25\"}",
        ];
        let progress = progress_from_headers(values.iter().copied()).unwrap();
        assert_eq!(progress.read_rows, 200);
        assert_eq!(progress.read_bytes, 1600);
        assert_eq!(progress.written_rows, 25);
        assert_eq!(progress.total_rows, Some(1_000));
        assert_eq!(progress_from_headers(std::iter::empty::<&str>()), None);
    }

    #[test]
    fn tracker_never_regresses_when_stale_pre_body_header_is_merged() {
        let mut tracker = StatementProgressTracker::new("q-123".to_string());
        tracker.observe_poll(PollSample {
            elapsed_ms: 850.0,
            read_rows: 1250,
            read_bytes: 10_000,
            total_rows: Some(1500),
            written_rows: 0,
            written_bytes: 0,
            memory_usage: 65_536,
        });
        // Stale pre-body X-ClickHouse-Progress header had only block 1.
        tracker.observe_header(
            "{\"read_rows\":\"250\",\"read_bytes\":\"2000\",\"elapsed_ns\":\"250000000\"}",
        );
        // Final X-ClickHouse-Summary carries written_rows on an INSERT SELECT.
        tracker.observe_header("{\"written_rows\":\"1500\",\"written_bytes\":\"12000\"}");

        let final_stats = tracker.to_server_statistics(false, Some(900.0));
        assert_eq!(final_stats.request_id.as_deref(), Some("q-123"));
        assert_eq!(final_stats.rows_scanned, Some(1250));
        assert_eq!(final_stats.bytes_scanned, Some(10_000));
        assert_eq!(final_stats.rows_written, Some(1500));
        assert_eq!(final_stats.bytes_written, Some(12_000));
        assert_eq!(final_stats.peak_memory_bytes, Some(65_536));
        assert_eq!(final_stats.rows_total, Some(1500));

        let raw: serde_json::Value = serde_json::from_str(&final_stats.raw_json).unwrap();
        assert_eq!(raw["source"], "clickhouse");
        assert_eq!(raw["live"], false);
        assert_eq!(raw["query_id"], "q-123");
        assert_eq!(raw["read_rows"], 1250);
        assert_eq!(raw["written_rows"], 1500);
        assert_eq!(raw["memory_usage"], 65_536);
    }

    #[test]
    fn poll_sql_carries_health_marker_and_escapes_quotes() {
        let sql = processes_poll_sql("q'id\\x");
        assert!(sql.starts_with("/* sqlly:health */ SELECT elapsed, read_rows, read_bytes, total_rows_approx, written_rows, written_bytes, memory_usage"));
        assert!(sql.contains("FROM system.processes WHERE query_id = 'q\\'id\\\\x'"));
        assert!(sql.ends_with("FORMAT TSV"));
    }

    #[test]
    fn poll_replies_parse_all_seven_columns_and_clamp_signed_memory() {
        let progress = parse_poll_reply("1.234\t500\t4000\t10000\t25\t200\t65536\n").unwrap();
        assert_eq!(
            progress,
            QueryProgress {
                elapsed_ms: 1234,
                read_rows: 500,
                read_bytes: 4000,
                written_rows: 25,
                written_bytes: 200,
                memory_usage: 65_536,
                total_rows: Some(10_000),
                total_bytes: None,
            }
        );
        // Negative Int64 `memory_usage` in system.processes clamps to 0 instead of dropping the sample.
        let unknown = parse_poll_reply("0.0004\t0\t0\t0\t0\t0\t-128\n").unwrap();
        assert_eq!(unknown.elapsed_ms, 0);
        assert_eq!(unknown.memory_usage, 0);
        assert_eq!(unknown.total_rows, None);
        assert_eq!(parse_poll_reply(""), None);
        assert_eq!(parse_poll_reply("not numbers"), None);
        assert_eq!(parse_poll_reply("1\t2\n"), None, "short rows are unusable");
    }

    #[test]
    fn access_denied_codes_are_detected() {
        assert!(is_access_denied_response(403, ""));
        assert!(is_access_denied_response(401, ""));
        assert!(is_access_denied_response(
            500,
            "Code: 497. DB::Exception: user: Not enough privileges. (ACCESS_DENIED)"
        ));
        assert!(is_access_denied_response(
            400,
            "Code: 516. DB::Exception: Authentication failed"
        ));
        assert!(!is_access_denied_response(
            500,
            "Code: 62. DB::Exception: Syntax error"
        ));
    }

    /// Bounded buffering, backpressure instead of loss, and clean close from
    /// both directions without deadlocking.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn channel_is_bounded_and_closes_cleanly() {
        let (tx, mut rx) = progress_channel(2);
        let sample = |i: u64| QueryProgress {
            elapsed_ms: i,
            read_rows: i,
            read_bytes: i * 8,
            ..QueryProgress::default()
        };

        // Bounded capacity: 2 slots fill immediately and the 3rd try_send reports Full.
        assert!(tx.try_send(sample(0)).is_ok());
        assert!(tx.try_send(sample(1)).is_ok());
        assert!(matches!(
            tx.try_send(sample(2)),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_))
        ));
        assert_eq!(rx.recv().await.unwrap().read_rows, 0);
        assert_eq!(rx.recv().await.unwrap().read_rows, 1);

        // Concurrent streaming past capacity drops nothing, and dropping tx closes rx.
        let producer = tokio::spawn(async move {
            for i in 0..50u64 {
                tx.send(sample(i)).await.unwrap();
            }
            // `tx` drops here when the task ends, closing the channel.
        });
        let mut received = Vec::new();
        while let Some(progress) = rx.recv().await {
            received.push(progress);
        }
        producer.await.unwrap();
        assert_eq!(received.len(), 50, "bounded channel drops nothing");
        assert_eq!(received[49].read_rows, 49);

        // Producer dropped synchronously: rx.recv() returns None immediately.
        let (tx_drop, mut rx_closed) = progress_channel(1);
        drop(tx_drop);
        assert_eq!(rx_closed.recv().await, None);

        // Consumer dropped: send reports ProgressChannelClosed immediately.
        let (tx_closed, rx_drop) = progress_channel(1);
        drop(rx_drop);
        assert_eq!(tx_closed.send(sample(1)).await, Err(ProgressChannelClosed));
    }
}

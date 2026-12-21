//! # Google BigQuery driver
//!
//! BigQuery over its REST v2 API, in the other drivers' shape:
//! [`open_client`] / [`execute_on_client`] for the streaming query path,
//! [`query_rows_on_client`] for small materialized reads, [`cancel_handle`]
//! for Cancel, [`dry_run`] for estimates and validation, and
//! [`BigQueryTransport`] implementing `crate::driver::SqlTransport`.
//!
//! A run is one job with an id made here, so a repeated submit is refused as
//! a duplicate instead of running (and being billed) twice. The whole text is
//! sent as one job, because splitting a script breaks its variables and
//! temporary tables; a script's results are read from its child jobs. Every
//! job carries the profile's byte cap.
//!
//! BigQuery has no read-only session. On a read-only connection the text must
//! pass the local screen, and then the server's own dry run must call every
//! statement a `SELECT` and show no routine that runs code elsewhere.
//!
//! Catalog requests ([`sqlly_intel::metadata::bigquery_dialect`]) are
//! answered from the free list and get calls and never start a job.
//!
//! [`request`], [`decode`], [`api`] and [`job`] are pure.

#![forbid(unsafe_code)]

pub mod api;
mod catalog;
mod client;
pub mod decode;
pub mod job;
pub mod request;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseSummary, DatabaseType, DisplayMessage, EventBus,
    MaterializedResultSet, ResultColumn, RowSender, ServerStatistics, StudioError, StudioResult,
};
use sqlly_intel::metadata::bigquery_dialect::CatalogRequest;
use sqlly_lang::seclex::{self, LexEngine};

use crate::driver::QueryStreamer;
pub use crate::driver::{ConnectionService, SqlTransport};
pub use client::{
    BigQueryCancelHandle, BigQueryClient, CancelOutcome, DEFAULT_HOST, TokenSource, cancel_handle,
    open_client, open_client_with, open_loopback_client, publish_cancel_outcome,
};
use client::{CallError, JobGuard, millis_since, pause};
use job::{DryRun, Job, ObjectRef, Outcome};
use request::{JobRef, QuerySpec};

/// The server answers sooner when the job ends.
const WAIT_MS: u32 = 10_000;

/// A small first page shows rows quickly; the rest come in larger ones.
const FIRST_PAGE_ROWS: u32 = 1_000;
const PAGE_ROWS: u32 = 10_000;

/// Result sets shown for one script; a loop can produce thousands.
const MAX_SCRIPT_RESULTS: usize = 200;

/// Rows kept by [`query_rows_on_client`].
const MAX_MATERIALIZED_ROWS: usize = 100_000;

/// How often a just-submitted job may be "not found" before it is believed.
const LOOKUP_ATTEMPTS: u32 = 5;

/// Where a run's results go.
enum Sink<'a, 'b> {
    Stream(&'a mut QueryStreamer<'b>),
    /// Keeps the first result set.
    Collect {
        set: &'a mut MaterializedResultSet,
        sets: usize,
    },
}

impl Sink<'_, '_> {
    async fn begin(&mut self, columns: Vec<ResultColumn>) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.begin_result_set(columns).await,
            Sink::Collect { set, sets } => {
                *sets += 1;
                if *sets == 1 {
                    set.columns = columns;
                }
                Ok(())
            }
        }
    }

    /// `Ok(false)` when no more rows are wanted.
    async fn push(&mut self, row: Vec<CellValue>) -> StudioResult<bool> {
        match self {
            Sink::Stream(streamer) => streamer.push_row(row).await,
            Sink::Collect { set, sets } => {
                if *sets != 1 || set.rows.len() >= MAX_MATERIALIZED_ROWS {
                    return Ok(false);
                }
                set.rows.push(row);
                Ok(true)
            }
        }
    }

    /// Show what has arrived before waiting for the next page.
    async fn flush(&mut self) {
        if let Sink::Stream(streamer) = self {
            streamer.flush_now().await;
        }
    }

    fn affected(&mut self, rows: u64) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.statement_completed(rows),
            Sink::Collect { .. } => Ok(()),
        }
    }

    fn message(&mut self, text: String) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.message(text),
            Sink::Collect { .. } => {
                tracing::info!("BigQuery: {text}");
                Ok(())
            }
        }
    }

    fn statistics(&mut self, statistics: ServerStatistics) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.server_statistics(statistics),
            Sink::Collect { .. } => Ok(()),
        }
    }
}

/// Marker prefix for zero-cost table previews routed through `tabledata.list`.
pub const PREVIEW_TAG: &str = "/* sqlly:bigquery-preview";

/// Default row cap when a preview marker omits `limit=`.
const DEFAULT_PREVIEW_ROWS: u32 = 100;

/// Parsed `/* sqlly:bigquery-preview project=... dataset=... table=... limit=... */` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRequest {
    pub project: Option<String>,
    pub dataset: String,
    pub table: String,
    pub max_rows: u32,
}

impl PreviewRequest {
    /// Parse a leading `/* sqlly:bigquery-preview ... */` marker.
    pub fn parse(sql: &str) -> Option<Self> {
        let trimmed = sql.trim();
        let rest = trimmed.strip_prefix(PREVIEW_TAG)?;
        let (body, _) = rest.split_once("*/")?;
        let mut project = None;
        let mut dataset = None;
        let mut table = None;
        let mut max_rows = DEFAULT_PREVIEW_ROWS;
        for token in split_preview_tokens(body) {
            let Some((key, raw_value)) = token.split_once('=') else {
                continue;
            };
            let value = raw_value
                .trim()
                .trim_matches(|c| matches!(c, '"' | '\'' | '`'));
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "project" => project = Some(value.to_string()),
                "dataset" | "schema" => dataset = Some(value.to_string()),
                "table" => table = Some(value.to_string()),
                "limit" | "max_rows" => {
                    if let Ok(n) = value.parse::<u32>()
                        && n > 0
                    {
                        max_rows = n;
                    }
                }
                _ => {}
            }
        }
        Some(Self {
            project,
            dataset: dataset?,
            table: table?,
            max_rows,
        })
    }
}

fn split_preview_tokens(body: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = None;
    let mut quote: Option<char> = None;
    for (idx, ch) in body.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None if matches!(ch, '"' | '\'' | '`') => {
                if start.is_none() {
                    start = Some(idx);
                }
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if let Some(s) = start.take() {
                    tokens.push(&body[s..idx]);
                }
            }
            None => {
                if start.is_none() {
                    start = Some(idx);
                }
            }
        }
    }
    if let Some(s) = start {
        tokens.push(&body[s..]);
    }
    tokens
}

/// Zero-cost table preview via `tabledata.list`: reads up to `max_rows` rows
/// directly from storage with zero bytes billed, even when
/// `require_partition_filter = true`.
pub async fn preview_table(
    profile: &ConnectionProfile,
    project: &str,
    dataset: &str,
    table: &str,
    max_rows: u32,
) -> StudioResult<MaterializedResultSet> {
    let client = open_client(profile).await?;
    preview_table_on_client(&client, project, dataset, table, max_rows).await
}

/// Zero-cost table preview on an already-open [`BigQueryClient`].
pub async fn preview_table_on_client(
    client: &BigQueryClient,
    project: &str,
    dataset: &str,
    table: &str,
    max_rows: u32,
) -> StudioResult<MaterializedResultSet> {
    let project = if project.trim().is_empty() {
        client.data_project()
    } else {
        project.trim()
    };
    let resolved_table = catalog::resolve_detail_name(client, project, dataset, table).await?;
    let meta = client
        .read(&request::get_table(
            project,
            dataset,
            &resolved_table,
            false,
        ))
        .await?;
    let fields = decode::schema_fields(&meta["schema"]).map_err(decode_error)?;
    let columns: Vec<ResultColumn> = fields.iter().map(decode::Field::to_result_column).collect();
    if fields.is_empty() || max_rows == 0 {
        return Ok(MaterializedResultSet {
            columns,
            rows: Vec::new(),
        });
    }
    let page = client
        .read(&request::tabledata_list(
            project,
            dataset,
            &resolved_table,
            max_rows,
        ))
        .await?;
    let mut rows = Vec::new();
    for row in page["rows"].as_array().into_iter().flatten() {
        rows.push(decode::decode_row(&fields, row).map_err(decode_error)?);
    }
    Ok(MaterializedResultSet { columns, rows })
}

/// Run text on an open client, streaming results through the shared driver
/// contract. The connection policy is applied before anything is sent.
pub async fn execute_on_client(
    client: &BigQueryClient,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    if let Some(request) = CatalogRequest::parse(sql) {
        let mut streamer = QueryStreamer::begin(events, rows_tx)?;
        let answer = catalog::answer(client, &request).await?;
        streamer.begin_result_set(answer.set.columns).await?;
        for row in answer.set.rows {
            if !streamer.push_row(row).await? {
                break;
            }
        }
        for note in answer.notes {
            streamer.message(note)?;
        }
        return streamer.finish().await;
    }
    if let Some(preview) = PreviewRequest::parse(sql) {
        let started = Instant::now();
        let mut streamer = QueryStreamer::begin(events, rows_tx)?;
        let project = preview
            .project
            .as_deref()
            .unwrap_or_else(|| client.data_project());
        let set = preview_table_on_client(
            client,
            project,
            &preview.dataset,
            &preview.table,
            preview.max_rows,
        )
        .await?;
        let row_count = set.rows.len() as u64;
        streamer.begin_result_set(set.columns).await?;
        for row in set.rows {
            if !streamer.push_row(row).await? {
                break;
            }
        }
        streamer.server_statistics(ServerStatistics {
            bytes_scanned: Some(0),
            bytes_billed: Some(0),
            result_rows: Some(row_count),
            client_duration_ms: Some(millis_since(started)),
            statement_type: Some("TABLEDATA_LIST".to_string()),
            ..ServerStatistics::default()
        })?;
        return streamer.finish().await;
    }
    let text = policed(profile, sql)?;
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    for unit in seclex::execution_units(&text, DatabaseType::BigQuery) {
        run(
            client,
            is_read_only(profile),
            &unit.text,
            Sink::Stream(&mut streamer),
        )
        .await?;
    }
    streamer.finish().await
}

/// The first result set of `sql`, for catalog requests and small reads.
/// Anything but a catalog request runs a job, so it is held to a read: the
/// local screen and the server's dry run must both call it a `SELECT`.
pub async fn query_rows_on_client(
    client: &BigQueryClient,
    sql: &str,
) -> StudioResult<MaterializedResultSet> {
    if let Some(request) = CatalogRequest::parse(sql) {
        let answer = catalog::answer(client, &request).await?;
        for note in &answer.notes {
            tracing::warn!("BigQuery catalog: {note}");
        }
        return Ok(answer.set);
    }
    if let Some(preview) = PreviewRequest::parse(sql) {
        let project = preview
            .project
            .as_deref()
            .unwrap_or_else(|| client.data_project());
        return preview_table_on_client(
            client,
            project,
            &preview.dataset,
            &preview.table,
            preview.max_rows,
        )
        .await;
    }
    if let Some(found) = sqlly_intel::query::safety::bigquery::first_non_read(sql) {
        return Err(StudioError::PermissionDenied(format!(
            "{}: {}",
            found.name, found.reason
        )));
    }
    let mut set = MaterializedResultSet::default();
    let sink = Sink::Collect {
        set: &mut set,
        sets: 0,
    };
    run(client, true, sql, sink).await?;
    Ok(set)
}

/// Validate and estimate `sql` without running it. Free. A query the server
/// rejects is an answer ([`DryRun::error`]), not a failure of the call.
pub async fn dry_run(client: &BigQueryClient, sql: &str) -> StudioResult<DryRun> {
    dry_run_with(client, &client.spec, sql).await
}

fn policed(profile: &ConnectionProfile, sql: &str) -> StudioResult<String> {
    let text = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql)?;
    // The dialect's own screen knows constructs the shared one does not.
    sqlly_intel::query::safety::bigquery::apply_bigquery_policy(profile, &text)?;
    Ok(text)
}

fn is_read_only(profile: &ConnectionProfile) -> bool {
    profile.enforce_read_only || profile.block_all_but_select
}

/// Jobs run and are billed in the billing project only. It is never guessed
/// from the data project: that could charge someone else.
fn require_billing_project(client: &BigQueryClient) -> StudioResult<()> {
    if client.spec.billing_project.is_empty() {
        return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
            "services.errors.bigquery_no_billing_project",
            "Choose the project that runs and pays for queries in the connection settings, then run this again.",
        )));
    }
    Ok(())
}

async fn dry_run_with(
    client: &BigQueryClient,
    spec: &QuerySpec,
    sql: &str,
) -> StudioResult<DryRun> {
    require_billing_project(client)?;
    let request = request::dry_run(spec, sql);
    match client.api.call(&request, &client.cancel).await {
        Ok(answer) => DryRun::from_job(&Job(answer)).map_err(decode_error),
        Err(CallError::Api(error)) if !error.is_unauthenticated() && !error.is_retryable() => {
            Ok(DryRun::failed(error))
        }
        Err(error) => Err(error.into_studio()),
    }
}

fn decode_error(error: decode::DecodeError) -> StudioError {
    StudioError::QueryExecution(error.to_string())
}

/// The location the profile names, or its default dataset's.
async fn known_location(client: &BigQueryClient) -> StudioResult<Option<String>> {
    if let Some(location) = &client.spec.location {
        return Ok(Some(location.clone()));
    }
    let Some(dataset) = &client.spec.default_dataset else {
        return Ok(None);
    };
    let (project, dataset) = request::split_dataset(dataset, &client.spec.data_project);
    match client.read(&request::get_dataset(project, dataset)).await {
        Ok(answer) => Ok(answer["location"].as_str().map(str::to_string)),
        Err(StudioError::QueryCancelled) => Err(StudioError::QueryCancelled),
        // The run itself will say what is wrong with the dataset.
        Err(_) => Ok(None),
    }
}

async fn run(
    client: &BigQueryClient,
    read_only: bool,
    sql: &str,
    mut sink: Sink<'_, '_>,
) -> StudioResult<()> {
    require_billing_project(client)?;
    let started = Instant::now();
    let mut spec = client.spec.clone();
    if client.use_session {
        let existing = client.session_id();
        spec.create_session = existing.is_none();
        spec.session_id = existing;
    }
    spec.location = known_location(client).await?;
    if read_only {
        let checked = verify_read(client, &spec, sql).await?;
        spec.location = spec.location.or(checked.location);
    } else if spec.location.is_none() {
        spec.location = dry_run_with(client, &spec, sql).await?.location;
    }

    let sent = JobRef {
        project: spec.billing_project.clone(),
        job_id: format!("sqlly_{}", uuid::Uuid::new_v4().simple()),
        location: spec.location.clone(),
    };
    let session = match &sink {
        Sink::Stream(streamer) => Some(streamer.session_id().clone()),
        Sink::Collect { .. } => None,
    };
    let mut guard = JobGuard::new(client, sent, session);
    let job = submit(client, &spec, sql, &mut guard).await?;
    let job = wait(client, job, &mut guard).await?;
    guard.settle();
    if client.use_session
        && let Some(sid) = job.session_id()
    {
        client.set_session_id(Some(sid));
    }

    let shown = show(client, &job, guard.job(), &mut sink).await;
    let mut statistics = job.statistics();
    statistics.client_duration_ms = Some(millis_since(started));
    if let Ok(total) = &shown {
        statistics.result_rows = *total;
    }
    for warning in job.warnings() {
        sink.message(format!("Warning: {warning}"))?;
    }
    sink.statistics(statistics)?;
    if job.statement_type().as_deref() != Some("SELECT") {
        catalog::forget_cached(client);
    }
    shown.map(|_| ())
}

/// Submit the job. When the answer is lost, the job is looked up by its id
/// instead of being sent under a new one.
async fn submit(
    client: &BigQueryClient,
    spec: &QuerySpec,
    sql: &str,
    guard: &mut JobGuard<'_>,
) -> StudioResult<Job> {
    let request = request::insert_job(spec, &guard.job().job_id, sql);
    let error = match client.api.call(&request, &client.cancel).await {
        Ok(answer) if Job(answer.clone()).is_job() => {
            let job = Job(answer);
            guard.update(job.reference(guard.job()));
            return Ok(job);
        }
        Ok(_) => CallError::Malformed("the answer does not describe a job".to_string()),
        Err(CallError::Cancelled) => return Err(StudioError::QueryCancelled),
        Err(error) => error,
    };
    match &error {
        // Refused: no job exists.
        CallError::Api(api) if !api.is_duplicate() && api.status < 500 => {
            guard.settle();
            return Err(error.into_studio());
        }
        CallError::SignIn(_) => {
            guard.settle();
            return Err(error.into_studio());
        }
        _ => {}
    }
    for attempt in 1..=LOOKUP_ATTEMPTS {
        match client
            .api
            .call(&request::get_job(guard.job()), &client.cancel)
            .await
        {
            Ok(answer) if Job(answer.clone()).is_job() => {
                let job = Job(answer);
                guard.update(job.reference(guard.job()));
                return Ok(job);
            }
            Err(CallError::Cancelled) => return Err(StudioError::QueryCancelled),
            Err(CallError::Api(api)) if api.is_not_found() && attempt < LOOKUP_ATTEMPTS => {
                pause(client, api::backoff(attempt, 1.0)).await?;
            }
            _ => break,
        }
    }
    Err(unknown_job(guard.job(), error))
}

/// Contact was lost while the job may be running. Not
/// `StudioError::Connection`: callers may rerun after that one, and a second
/// run could be billed twice.
fn unknown_job(job: &JobRef, error: CallError) -> StudioError {
    let detail = match error {
        CallError::Cancelled => return StudioError::QueryCancelled,
        CallError::Api(error) => error.message,
        CallError::Lost(detail) | CallError::Malformed(detail) => detail,
        CallError::SignIn(error) => error.to_string(),
    };
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(
            "services.errors.bigquery_job_unknown",
            format!(
                "SQLLY lost track of BigQuery job {} and asked BigQuery to cancel it. It may still finish and be billed, so check it before running this again. ({detail})",
                job.job_id
            ),
        )
        .with_arg("job", job.job_id.as_str())
        .with_arg("detail", detail),
    )
}

/// Wait until the job is done and return its final state.
async fn wait(
    client: &BigQueryClient,
    mut job: Job,
    guard: &mut JobGuard<'_>,
) -> StudioResult<Job> {
    while !job.is_done() {
        let asked = Instant::now();
        let request = request::wait_for_job(guard.job(), WAIT_MS);
        let failed = match client.api.call(&request, &client.cancel).await {
            Ok(answer) if answer["jobComplete"] == Value::Bool(true) => None,
            Ok(_) => {
                // The server normally holds the call; never spin if not.
                if asked.elapsed() < Duration::from_secs(1) {
                    pause(client, Duration::from_secs(1)).await?;
                }
                continue;
            }
            // A failed job answers this call with its error.
            Err(CallError::Api(error)) => Some(error),
            Err(error) => return Err(unknown_job(guard.job(), error)),
        };
        let answer = client
            .api
            .call(&request::get_job(guard.job()), &client.cancel)
            .await
            .map_err(|error| unknown_job(guard.job(), error))?;
        job = Job(answer);
        if job.is_done() {
            break;
        }
        if let Some(error) = failed {
            return Err(unknown_job(guard.job(), CallError::Api(error)));
        }
        pause(client, Duration::from_secs(1)).await?;
    }
    guard.update(job.reference(guard.job()));
    Ok(job)
}

/// Show a finished job's results; returns the row count of a single result.
async fn show(
    client: &BigQueryClient,
    job: &Job,
    reference: &JobRef,
    sink: &mut Sink<'_, '_>,
) -> StudioResult<Option<u64>> {
    let outcome = job.outcome();
    let failure = job.failure().map(|error| {
        if error.reason == "stopped" && client.cancel.is_cancelled() {
            StudioError::QueryCancelled
        } else {
            error.into_studio()
        }
    });
    if outcome == Outcome::Script {
        // Statements before a failure ran and were billed: show them first.
        let shown = show_script(client, reference, sink).await;
        return match failure {
            Some(failure) => Err(failure),
            None => shown.map(|()| None),
        };
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    match outcome {
        Outcome::Affected(rows) => {
            sink.affected(rows)?;
            Ok(None)
        }
        Outcome::Rows | Outcome::Script => stream_rows(client, reference, sink).await,
    }
}

/// Each statement's result, in the order they ran.
async fn show_script(
    client: &BigQueryClient,
    parent: &JobRef,
    sink: &mut Sink<'_, '_>,
) -> StudioResult<()> {
    let listed = catalog::list_all(client, &request::child_jobs(parent), "jobs").await?;
    // Listed newest first.
    let children: Vec<Job> = listed
        .items
        .into_iter()
        .rev()
        .map(Job)
        .filter(|child| !child.is_expression() && child.failure().is_none())
        .collect();
    for child in children.iter().take(MAX_SCRIPT_RESULTS) {
        let rows = match child.outcome() {
            Outcome::Rows => stream_rows(client, &child.reference(parent), sink).await?,
            Outcome::Affected(rows) => {
                sink.affected(rows)?;
                None
            }
            Outcome::Script => continue,
        };
        let mut stats = child.statistics();
        if rows.is_some() {
            stats.result_rows = rows;
        }
        if !stats.is_empty() {
            sink.statistics(stats)?;
        }
    }
    if children.len() > MAX_SCRIPT_RESULTS || listed.truncated {
        sink.message(format!(
            "The script ran more statements than SQLLY shows; these are the first {}.",
            children.len().min(MAX_SCRIPT_RESULTS)
        ))?;
    }
    Ok(())
}

/// Read a finished job's rows page by page. Only a missing page token ends
/// the result: pages vary in size.
async fn stream_rows(
    client: &BigQueryClient,
    job: &JobRef,
    sink: &mut Sink<'_, '_>,
) -> StudioResult<Option<u64>> {
    let mut page = read_page(client, job, &request::result_page(job, FIRST_PAGE_ROWS)).await?;
    let fields = decode::schema_fields(&page["schema"]).map_err(decode_error)?;
    if fields.is_empty() {
        sink.affected(0)?;
        return Ok(None);
    }
    sink.begin(fields.iter().map(decode::Field::to_result_column).collect())
        .await?;
    let total = job::int(&page["totalRows"]);
    let mut seen = 0u64;
    let mut tokens = HashSet::new();
    loop {
        for row in page["rows"].as_array().into_iter().flatten() {
            let cells = decode::decode_row(&fields, row).map_err(decode_error)?;
            seen += 1;
            if !sink.push(cells).await? {
                return Ok(total);
            }
        }
        let Some(token) = next_token(&page, "pageToken") else {
            break;
        };
        if !tokens.insert(token.clone()) {
            return Err(incomplete(job, seen, total));
        }
        sink.flush().await;
        let next = request::result_page(job, PAGE_ROWS).next_page(&token);
        page = read_page(client, job, &next).await?;
    }
    if total.is_some_and(|total| total != seen) {
        return Err(incomplete(job, seen, total));
    }
    Ok(total)
}

fn next_token(page: &Value, name: &str) -> Option<String> {
    page[name]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

fn incomplete(job: &JobRef, seen: u64, total: Option<u64>) -> StudioError {
    let total = total.map_or_else(|| "an unknown number of".to_string(), |n| n.to_string());
    StudioError::QueryExecution(format!(
        "the result is incomplete: BigQuery sent {seen} of {total} rows of job {}",
        job.job_id
    ))
}

async fn read_page(
    client: &BigQueryClient,
    job: &JobRef,
    request: &request::ApiRequest,
) -> StudioResult<Value> {
    match client.api.call(request, &client.cancel).await {
        Ok(page) if page["jobComplete"] != Value::Bool(true) => Err(StudioError::QueryExecution(
            format!("BigQuery sent no result for job {}", job.job_id),
        )),
        Ok(page) => Ok(page),
        // The job ran, so this must not look like a connection that may be
        // retried with a new run.
        Err(CallError::Lost(detail)) => Err(StudioError::QueryExecution(format!(
            "job {} finished, but its result could not be read: {detail}",
            job.job_id
        ))),
        Err(error) => Err(error.into_studio()),
    }
}

/// The server-side half of read-only: every statement must dry-run as a
/// `SELECT`, and no routine it uses may run code outside BigQuery. Returns
/// the dry run of the whole text.
async fn verify_read(client: &BigQueryClient, spec: &QuerySpec, sql: &str) -> StudioResult<DryRun> {
    let whole = dry_run_with(client, spec, sql).await?;
    let mut routines = whole.referenced_routines.clone();
    if whole.statement_type.as_deref() == Some("SCRIPT") && whole.error.is_none() {
        // A script's dry run does not say what its statements are.
        for (start, end) in seclex::split_top_level(sql, LexEngine::BigQuery) {
            let piece = seclex::strip_leading_trivia(&sql[start..end], LexEngine::BigQuery);
            if piece.trim().is_empty() {
                continue;
            }
            let dry = dry_run_with(client, spec, piece).await?;
            require_select(&dry)?;
            routines.extend(dry.referenced_routines);
        }
    } else {
        require_select(&whole)?;
    }
    for routine in &routines {
        require_local_routine(client, routine).await?;
    }
    Ok(whole)
}

fn require_select(dry: &DryRun) -> StudioResult<()> {
    if let Some(problem) = &dry.error {
        return Err(api::ApiError {
            status: 0,
            reason: problem.reason.clone(),
            message: problem.message.clone(),
        }
        .into_studio());
    }
    if dry.statement_type.as_deref() == Some("SELECT") {
        return Ok(());
    }
    let kind = dry.statement_type.as_deref().unwrap_or("unknown");
    Err(StudioError::PermissionDeniedMessage(
        DisplayMessage::new(
            "services.errors.bigquery_not_a_read",
            format!(
                "BigQuery calls this statement {kind}, not SELECT, so a read-only connection does not run it."
            ),
        )
        .with_arg("kind", kind),
    ))
}

async fn require_local_routine(client: &BigQueryClient, routine: &ObjectRef) -> StudioResult<()> {
    let name = format!("{}.{}.{}", routine.project, routine.dataset, routine.name);
    let request = request::get_routine(&routine.project, &routine.dataset, &routine.name);
    let local = match client.read(&request).await {
        Ok(found) => {
            matches!(found["language"].as_str(), Some("SQL" | "JAVASCRIPT"))
                && found.get("remoteFunctionOptions").is_none()
                && found.get("sparkOptions").is_none()
                && found["routineType"].as_str() != Some("PROCEDURE")
        }
        Err(StudioError::QueryCancelled) => return Err(StudioError::QueryCancelled),
        Err(_) => false,
    };
    if local {
        return Ok(());
    }
    Err(StudioError::PermissionDeniedMessage(
        DisplayMessage::new(
            "services.errors.bigquery_routine_not_allowed",
            format!(
                "The query uses {name}, which may run code outside BigQuery or could not be checked, so a read-only connection does not run it."
            ),
        )
        .with_arg("routine", name),
    ))
}

/// `SqlTransport` over one client per call.
#[derive(Debug, Default, Clone, Copy)]
pub struct BigQueryTransport;

#[async_trait::async_trait]
impl SqlTransport for BigQueryTransport {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        test_client(&open_client(profile).await?, profile.timeout()).await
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

/// Check the sign-in, the billing project and the right to create jobs, with
/// a dry run: nothing runs and nothing is billed.
pub async fn test_client(client: &BigQueryClient, timeout: Duration) -> StudioResult<()> {
    let dry = tokio::time::timeout(timeout, dry_run(client, "SELECT 1"))
        .await
        .map_err(|_| {
            StudioError::Connection(format!("BigQuery did not answer within {timeout:?}"))
        })??;
    match dry.error {
        None => Ok(()),
        Some(problem) => Err(api::ApiError {
            status: 0,
            reason: problem.reason,
            message: problem.message,
        }
        .into_studio()),
    }
}

/// The projects to show: the connection's own, the ones added by hand, and
/// those the sign-in can list.
pub async fn list_databases_on_client(
    client: &BigQueryClient,
) -> StudioResult<Vec<DatabaseSummary>> {
    Ok(catalog::projects(client)
        .await?
        .0
        .into_iter()
        .map(|name| DatabaseSummary {
            name,
            state: "ONLINE".to_string(),
            compatibility_level: None,
        })
        .collect())
}

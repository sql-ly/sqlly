//! # Databricks SQL driver
//!
//! Databricks SQL warehouses over the Statement Execution API, in the other
//! drivers' shape: [`open_client`] / [`execute_on_client`] for the streaming
//! query path, [`query_rows_on_client`] for small materialized reads,
//! [`cancel_handle`] for Cancel, and [`DatabricksTransport`] implementing
//! `crate::driver::SqlTransport`.
//!
//! A statement is submitted without waiting, polled until it ends, and its
//! rows are read from Arrow files behind short-lived links ([`statement`]).
//! The API keeps no session: the catalog and schema travel with every
//! request, `USE` is applied here, and scripts that depend on a transaction
//! are refused before anything is sent.
//!
//! Compute costs money, so nothing here starts it quietly. Catalog requests
//! ([`catalog`]) are answered from the Unity Catalog REST API, which needs no
//! warehouse. Before a run the warehouse's state is read, and a stopped one
//! is an error the UI turns into a question ([`warehouse_start_required`])
//! unless the connection allows starting it.

#![forbid(unsafe_code)]

pub mod api;
pub mod catalog;
pub mod cells;
mod http;
mod statement;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use arrow::ipc::reader::StreamReader;
use futures::StreamExt;
use serde_json::json;
use sqlly_core::warehouse::{DatabricksSettings, WarehouseSettings};
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionId, ConnectionProfile, DatabaseSummary, DatabaseType,
    DisplayMessage, EventBus, EventPayload, MaterializedResultSet, ResultColumn, RowSender,
    ServerStatistics, SessionId, StudioError, StudioResult,
};
use sqlly_intel::metadata::databricks_dialect::CatalogRequest;
use sqlly_lang::seclex::{ExecUnit, LexEngine, execution_units, strip_leading_trivia};
use tokio_util::sync::CancellationToken;

use crate::driver::QueryStreamer;
pub use crate::driver::{ConnectionService, SqlTransport};
use api::{Delivery, Malformed, Target, Warehouse, WarehouseState};
use cells::{arrow_cell, text_cell};
pub use http::TokenRefresher;
use http::{Api, CallError, Verb};
pub use statement::{CancelOutcome, RUN_UNKNOWN_KEY};
use statement::{ChunkRows, Finished, Tracker};

/// Message key of the question a stopped warehouse raises.
pub const WAREHOUSE_STOPPED_KEY: &str = "services.databricks.errors.warehouse_stopped";

/// How long a finished run waits for its figures. Query history can lag, and
/// figures are not worth holding the run open for.
const STATISTICS_PATIENCE: Duration = Duration::from_millis(1500);

/// Statements whose figures are looked up after one run.
const MAX_STATISTICS_STATEMENTS: usize = 20;

/// Tabs remembered before all of them are dropped, so closed tabs cannot
/// accumulate.
const MAX_SESSIONS: usize = 512;

/// Identifies one editor tab on one connection for persisting `USE CATALOG` /
/// `USE SCHEMA` across [`DatabricksClient`] reconnects.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    connection: ConnectionId,
    tab: String,
}

impl SessionKey {
    pub fn new(profile: &ConnectionProfile, tab: &str) -> Self {
        Self {
            connection: profile.id,
            tab: tab.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct RememberedTarget {
    origin_catalog: Option<String>,
    origin_schema: Option<String>,
    catalog: Option<String>,
    schema: Option<String>,
}

type SessionStore = parking_lot::Mutex<HashMap<SessionKey, RememberedTarget>>;

fn session_store() -> &'static SessionStore {
    static STORE: OnceLock<SessionStore> = OnceLock::new();
    STORE.get_or_init(SessionStore::default)
}

/// Remember the tab's active catalog/schema after `USE CATALOG` / `USE SCHEMA`.
pub fn remember_session(key: &SessionKey, origin: &Target, target: &Target) {
    let mut store = session_store().lock();
    if store.len() >= MAX_SESSIONS && !store.contains_key(key) {
        store.clear();
    }
    let (origin_catalog, origin_schema) = store
        .remove(key)
        .filter(|r| r.origin_catalog == origin.catalog && r.origin_schema == origin.schema)
        .map_or_else(
            || (origin.catalog.clone(), origin.schema.clone()),
            |r| (r.origin_catalog, r.origin_schema),
        );
    store.insert(
        key.clone(),
        RememberedTarget {
            origin_catalog,
            origin_schema,
            catalog: target.catalog.clone(),
            schema: target.schema.clone(),
        },
    );
}

/// Recall a tab's remembered catalog/schema unless the user has since chosen a
/// different one on the profile or catalog picker.
pub fn recall_session(key: &SessionKey, profile_target: Target) -> Target {
    let store = session_store().lock();
    let Some(remembered) = store.get(key) else {
        return profile_target;
    };
    let same_catalog = profile_target.catalog == remembered.origin_catalog
        || profile_target.catalog == remembered.catalog;
    let (catalog, schema) = if same_catalog && profile_target.schema == remembered.origin_schema {
        (remembered.catalog.clone(), remembered.schema.clone())
    } else {
        (profile_target.catalog, profile_target.schema)
    };
    Target {
        warehouse_id: profile_target.warehouse_id,
        catalog,
        schema,
    }
}

/// Forget any remembered `USE` context for `key`.
pub fn forget_session(key: &SessionKey) {
    session_store().lock().remove(key);
}

struct Running {
    session: SessionId,
    tracker: Option<Arc<Tracker>>,
}

type RunningSlot = Arc<parking_lot::Mutex<Option<Running>>>;

/// A Databricks "connection": the workspace, the sign-in and the context each
/// request repeats. Nothing is held open on the server between requests.
pub struct DatabricksClient {
    api: Api,
    origin: Target,
    target: parking_lot::Mutex<Target>,
    session: Option<SessionKey>,
    start_without_asking: bool,
    statement_timeout: Option<Duration>,
    running: RunningSlot,
    cancel: CancellationToken,
}

impl DatabricksClient {
    /// The workspace's base URL (`https://dbc-….cloud.databricks.com`).
    pub fn base_url(&self) -> &str {
        self.api.base_url()
    }

    /// Current active catalog for this tab/client.
    pub fn current_catalog(&self) -> Option<String> {
        self.target.lock().catalog.clone()
    }

    /// Current active schema for this tab/client.
    pub fn current_schema(&self) -> Option<String> {
        self.target.lock().schema.clone()
    }

    /// Renew the token with `refresher` when the server refuses it, instead
    /// of failing a run whose token ran out half way.
    pub fn with_token_refresher(mut self, refresher: TokenRefresher) -> Self {
        self.api.set_refresher(refresher);
        self
    }

    fn target(&self) -> Target {
        self.target.lock().clone()
    }

    fn scope<'a>(&'a self, target: &'a Target) -> catalog::Scope<'a> {
        catalog::Scope {
            api: &self.api,
            catalog: target.catalog.as_deref(),
            schema: target.schema.as_deref(),
            warehouse_id: &target.warehouse_id,
        }
    }
}

fn settings(profile: &ConnectionProfile) -> DatabricksSettings {
    match &profile.warehouse {
        Some(WarehouseSettings::Databricks(settings)) => settings.clone(),
        _ => DatabricksSettings::default(),
    }
}

fn named(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The bearer token: a pasted access token, or the one the app minted for a
/// browser or service principal sign-in.
fn bearer_token(profile: &ConnectionProfile) -> StudioResult<String> {
    let token = match &profile.authentication {
        AuthenticationType::AuthToken { secret_ref } => Some(secret_ref.resolve()?),
        AuthenticationType::Warehouse(_) => profile.runtime_cloud_iam_token.clone(),
        _ => None,
    };
    named(token.as_deref()).ok_or_else(|| {
        StudioError::AuthenticationMessage(DisplayMessage::new(
            "services.databricks.errors.not_signed_in",
            "This connection has no Databricks sign-in yet. Paste an access token, sign in with the browser, or enter a service principal.",
        ))
    })
}

/// Open a client for the profile. Checks the address and finds the token;
/// nothing is sent until the first request.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<DatabricksClient> {
    open_client_for_session(profile, None).await
}

/// Open a client for the profile bound to an optional editor tab `session`,
/// recalling any `USE CATALOG` / `USE SCHEMA` persisted for `(connection, tab)`.
pub async fn open_client_for_session(
    profile: &ConnectionProfile,
    session: Option<&str>,
) -> StudioResult<DatabricksClient> {
    let host = http::workspace_host(&profile.server)?;
    let ready = sqlly_core::external_secret::ready(profile).await?;
    let profile = ready.as_ref();
    client_at(profile, format!("https://{host}"), false, session)
}

/// [`open_client`] against a scripted server on this machine.
#[doc(hidden)]
pub async fn open_client_for_tests(
    profile: &ConnectionProfile,
    base_url: &str,
) -> StudioResult<DatabricksClient> {
    open_client_for_tests_with_session(profile, base_url, None).await
}

/// [`open_client_for_session`] against a scripted server on this machine.
#[doc(hidden)]
pub async fn open_client_for_tests_with_session(
    profile: &ConnectionProfile,
    base_url: &str,
    session: Option<&str>,
) -> StudioResult<DatabricksClient> {
    if !base_url.starts_with("http://127.0.0.1:") || base_url.contains('@') {
        return Err(StudioError::InvalidProfile(
            "test servers must be on this machine".to_string(),
        ));
    }
    client_at(profile, base_url.to_string(), true, session)
}

fn client_at(
    profile: &ConnectionProfile,
    base_url: String,
    loopback: bool,
    session: Option<&str>,
) -> StudioResult<DatabricksClient> {
    let settings = settings(profile);
    let token = bearer_token(profile)?;
    let origin = Target {
        warehouse_id: settings.warehouse_id.trim().to_string(),
        catalog: named(profile.database.as_deref()),
        schema: named(settings.schema.as_deref()),
    };
    let session = session.map(|tab| SessionKey::new(profile, tab));
    let target = match &session {
        Some(key) => recall_session(key, origin.clone()),
        None => origin.clone(),
    };
    Ok(DatabricksClient {
        api: Api::new(profile, base_url, token, loopback)?,
        origin,
        target: parking_lot::Mutex::new(target),
        session,
        start_without_asking: settings.start_without_asking,
        statement_timeout: profile.statement_timeout(),
        running: RunningSlot::default(),
        cancel: CancellationToken::new(),
    })
}

/// A stopped warehouse, as carried by the error a run ends with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarehouseStart {
    pub warehouse_id: String,
    pub warehouse: String,
    /// The state the server reported (`STOPPED`), or `UNKNOWN`.
    pub state: String,
}

/// The stopped warehouse behind `error`, when the run ended only because
/// starting it needs the user's consent. Nothing was submitted. After a yes,
/// run again with [`allow_warehouse_start`].
pub fn warehouse_start_required(error: &StudioError) -> Option<WarehouseStart> {
    let StudioError::Message(message) = error else {
        return None;
    };
    if message.key() != Some(WAREHOUSE_STOPPED_KEY) {
        return None;
    }
    let argument = |name: &str| {
        message
            .arguments()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.to_string())
            .unwrap_or_default()
    };
    Some(WarehouseStart {
        warehouse_id: argument("id"),
        warehouse: argument("warehouse"),
        state: argument("state"),
    })
}

/// A copy of `profile` that may start its warehouse, for the one run the user
/// agreed to.
pub fn allow_warehouse_start(profile: &ConnectionProfile) -> ConnectionProfile {
    let mut profile = profile.clone();
    let mut settings = settings(&profile);
    settings.start_without_asking = true;
    profile.warehouse = Some(WarehouseSettings::Databricks(settings));
    profile
}

fn start_question(id: &str, name: &str, state: &str) -> StudioError {
    StudioError::Message(
        DisplayMessage::new(
            WAREHOUSE_STOPPED_KEY,
            format!(
                "SQL warehouse {name} ({id}) is not running (state: {state}). Running this query would start it, and Databricks bills for the time it runs. Nothing was sent."
            ),
        )
        .with_arg("warehouse", name)
        .with_arg("id", id)
        .with_arg("state", state),
    )
}

async fn fetch_warehouse(api: &Api, id: &str) -> Result<Warehouse, CallError> {
    if id.is_empty() {
        return Err(CallError::Local(StudioError::InvalidProfileMessage(
            DisplayMessage::new(
                "services.databricks.errors.no_warehouse",
                "Choose a SQL warehouse for this connection. Browsing works without one, but a query needs it.",
            ),
        )));
    }
    let reply = api.get(&api::warehouse_path(id), &[]).await?;
    api::parse_json(&reply)
        .ok()
        .and_then(|value| api::parse_warehouse(&value))
        .ok_or_else(|| {
            CallError::Unusable("the server's description of the warehouse is unreadable".into())
        })
}

fn warehouse_gone(id: &str) -> StudioError {
    StudioError::InvalidProfileMessage(
        DisplayMessage::new(
            "services.databricks.errors.warehouse_gone",
            format!(
                "SQL warehouse {id} does not exist in this workspace any more. Choose another one for this connection."
            ),
        )
        .with_arg("id", id),
    )
}

/// The connection's warehouse as it is now. Never starts it.
pub async fn warehouse_status(client: &DatabricksClient) -> StudioResult<Warehouse> {
    let id = client.target().warehouse_id;
    match fetch_warehouse(&client.api, &id).await {
        Ok(warehouse) => Ok(warehouse),
        Err(error) if error.is_not_found() => Err(warehouse_gone(&id)),
        Err(error) => Err(error.into_studio()),
    }
}

/// Every warehouse the user may see, by name.
pub async fn list_warehouses(client: &DatabricksClient) -> StudioResult<Vec<Warehouse>> {
    catalog::warehouses(&client.api)
        .await
        .map_err(CallError::into_studio)
}

/// Start the connection's warehouse. Billed: only on the user's request.
pub async fn start_warehouse(client: &DatabricksClient) -> StudioResult<()> {
    change_warehouse(client, "start").await
}

pub async fn stop_warehouse(client: &DatabricksClient) -> StudioResult<()> {
    change_warehouse(client, "stop").await
}

async fn change_warehouse(client: &DatabricksClient, change: &str) -> StudioResult<()> {
    let id = client.target().warehouse_id;
    if id.is_empty() {
        return warehouse_status(client).await.map(drop);
    }
    let path = format!("{}/{change}", api::warehouse_path(&id));
    client
        .api
        .call(Verb::Post, &path, &[], Some(&json!({})))
        .await
        .map(drop)
        .map_err(CallError::into_studio)
}

/// Refuse to go on when a run would start compute the user did not agree to.
/// Returns the warehouse's name when it is known.
async fn ensure_warehouse(client: &DatabricksClient) -> StudioResult<Option<String>> {
    let id = client.target().warehouse_id;
    let warehouse = match fetch_warehouse(&client.api, &id).await {
        Ok(warehouse) => warehouse,
        Err(error) if error.is_not_found() => return Err(warehouse_gone(&id)),
        // A token limited to running SQL may not read the state. Then the
        // warehouse has to count as stopped.
        Err(CallError::Refused(error)) if error.status == 403 => {
            return if client.start_without_asking {
                Ok(None)
            } else {
                Err(start_question(&id, &id, "UNKNOWN"))
            };
        }
        Err(error) => return Err(error.into_studio()),
    };
    match &warehouse.state {
        WarehouseState::Running | WarehouseState::Starting => Ok(Some(warehouse.name)),
        WarehouseState::Deleting | WarehouseState::Deleted => Err(warehouse_gone(&id)),
        _ if client.start_without_asking => Ok(Some(warehouse.name)),
        state => Err(start_question(&id, &warehouse.name, state.code())),
    }
}

/// Where a run's rows go.
enum Sink<'s, 'e> {
    Stream(&'s mut QueryStreamer<'e>),
    /// Keeps the first result set only.
    Collect {
        set: &'s mut Option<MaterializedResultSet>,
        is_first: bool,
    },
}

impl Sink<'_, '_> {
    async fn begin(&mut self, columns: Vec<ResultColumn>) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.begin_result_set(columns).await,
            Sink::Collect { set, is_first } => {
                *is_first = set.is_none();
                if *is_first {
                    **set = Some(MaterializedResultSet {
                        columns,
                        rows: Vec::new(),
                    });
                }
                Ok(())
            }
        }
    }

    /// `false` when nobody reads the rows any more.
    async fn push(&mut self, row: Vec<CellValue>) -> StudioResult<bool> {
        match self {
            Sink::Stream(streamer) => streamer.push_row(row).await,
            Sink::Collect { set, is_first } => {
                if let (true, Some(set)) = (*is_first, (**set).as_mut()) {
                    set.rows.push(row);
                }
                Ok(true)
            }
        }
    }

    async fn flush(&mut self) {
        if let Sink::Stream(streamer) = self {
            streamer.flush_now().await;
        }
    }

    fn no_rows(&mut self) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.statement_completed(0),
            Sink::Collect { .. } => Ok(()),
        }
    }

    fn message(&mut self, text: String) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.message(text),
            Sink::Collect { .. } => Ok(()),
        }
    }

    fn catalog_changed(&mut self, catalog: &str) -> StudioResult<()> {
        match self {
            Sink::Stream(streamer) => streamer.database_changed(catalog),
            Sink::Collect { .. } => Ok(()),
        }
    }
}

/// Read every row of a finished statement into `sink`. `false` when the
/// reader went away, which leaves the statement to be cancelled.
async fn pump(finished: &mut Finished, sink: &mut Sink<'_, '_>) -> StudioResult<bool> {
    let columns = finished.manifest.columns.clone();
    if columns.is_empty() {
        sink.no_rows()?;
        finished.finish();
        return Ok(true);
    }
    sink.begin(columns.iter().map(api::Column::to_result_column).collect())
        .await?;
    let wrong_width = |found: usize| {
        Malformed(format!(
            "a result row has {found} values for {} columns",
            columns.len()
        ))
    };
    let mut seen = 0u64;
    let mut chunks = finished.chunks();
    while let Some(chunk) = chunks.next().await {
        match chunk? {
            ChunkRows::Text(rows) => {
                for row in rows {
                    if row.len() != columns.len() {
                        return Err(wrong_width(row.len()).into());
                    }
                    let cells = columns
                        .iter()
                        .zip(&row)
                        .map(|(column, value)| text_cell(column, value.as_deref()))
                        .collect();
                    seen += 1;
                    if !sink.push(cells).await? {
                        return Ok(false);
                    }
                }
            }
            ChunkRows::Arrow(file) => {
                let reader = StreamReader::try_new(std::io::Cursor::new(file), None)
                    .map_err(|e| unreadable_file(&e))?;
                for batch in reader {
                    let batch = batch.map_err(|e| unreadable_file(&e))?;
                    if batch.num_columns() != columns.len() {
                        return Err(wrong_width(batch.num_columns()).into());
                    }
                    for row in 0..batch.num_rows() {
                        let cells = batch
                            .columns()
                            .iter()
                            .map(|column| arrow_cell(column.as_ref(), row))
                            .collect::<Result<Vec<_>, _>>()?;
                        seen += 1;
                        if !sink.push(cells).await? {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        sink.flush().await;
    }
    if let Some(expected) = finished.manifest.row_count
        && expected != seen
    {
        return Err(Malformed(format!(
            "the result is incomplete: Databricks announced {expected} rows but sent {seen}"
        ))
        .into());
    }
    if finished.manifest.truncated {
        sink.message(
            "Databricks cut this result short at its size limit, so rows are missing. Filter or aggregate the query, or write the result to a table.".to_string(),
        )?;
    }
    finished.finish();
    Ok(true)
}

fn unreadable_file(error: &arrow::error::ArrowError) -> StudioError {
    StudioError::QueryExecution(format!(
        "a result file from Databricks is damaged or incomplete: {error}"
    ))
}

/// One executed statement's locally measured facts, for per-statement
/// statistics.
struct ExecutedStatement {
    id: String,
    client_duration_ms: f64,
    rows: Option<u64>,
    bytes: Option<u64>,
}

/// What a run did, for its statistics.
#[derive(Default)]
struct Report {
    statements: Vec<ExecutedStatement>,
}

/// Run the units in order, stopping at the first failure.
async fn run_units(
    client: &DatabricksClient,
    script: &str,
    units: &[ExecUnit],
    delivery: Delivery,
    sink: &mut Sink<'_, '_>,
    report: &mut Report,
) -> StudioResult<()> {
    let mut target = client.target();
    let mut warned = false;
    for unit in units {
        if let Some(change) = parse_use(&unit.text) {
            apply_use(client, &mut target, change, sink).await?;
            continue;
        }
        if !warned && leaves_session_state(&unit.text) {
            warned = true;
            sink.message(
                "Each statement runs in a session of its own, so variables, SET options and temporary views are gone when it ends. To use them together, put the statements in one BEGIN … END script.".to_string(),
            )?;
        }
        let tracker = Arc::new(Tracker::default());
        if let Some(running) = client.running.lock().as_mut() {
            running.tracker = Some(Arc::clone(&tracker));
        }
        let stmt_started = Instant::now();
        let mut finished = statement::run(
            &client.api,
            tracker,
            &target,
            &unit.text,
            delivery,
            client.statement_timeout,
        )
        .await
        .map_err(|error| with_script_position(error, script, unit))?;
        let id = finished.id.clone();
        let rows = finished.manifest.row_count;
        let bytes = finished.manifest.byte_count;
        let keep_going = pump(&mut finished, sink).await?;
        report.statements.push(ExecutedStatement {
            id,
            client_duration_ms: stmt_started.elapsed().as_secs_f64() * 1000.0,
            rows,
            bytes,
        });
        if !keep_going {
            break;
        }
    }
    Ok(())
}

/// The server counts lines from the start of the statement it got. For a
/// statement further down the script, say where that is in the editor.
fn with_script_position(error: StudioError, script: &str, unit: &ExecUnit) -> StudioError {
    let StudioError::QueryExecution(text) = error else {
        return error;
    };
    match api::error_position(&text) {
        Some(at) if unit.start > 0 => {
            let (line, column) = api::script_position(script, unit.start, at);
            StudioError::QueryExecution(format!(
                "{text}\nIn this script: line {line}, column {column}."
            ))
        }
        _ => StudioError::QueryExecution(text),
    }
}

/// What a `USE` statement selects.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UseChange {
    catalog: Option<String>,
    schema: Option<String>,
}

fn skip_trivia(text: &str) -> &str {
    strip_leading_trivia(text, LexEngine::Databricks)
}

/// Read `USE [CATALOG|SCHEMA|DATABASE] name` and `SET CATALOG name`. `None`
/// for anything else, `IDENTIFIER(…)` included, which then goes to the server.
fn parse_use(unit: &str) -> Option<UseChange> {
    let rest = skip_trivia(unit);
    let (verb, rest) = take_word(rest)?;
    let (object, after_object) = take_word(rest).unwrap_or_default();
    let is_set = verb.eq_ignore_ascii_case("SET");
    if !is_set && !verb.eq_ignore_ascii_case("USE") {
        return None;
    }
    let object = object.to_ascii_uppercase();
    if object == "CATALOG" && !skip_trivia(after_object).is_empty() {
        let names = take_names(after_object)?;
        let [catalog] = names.as_slice() else {
            return None;
        };
        return Some(UseChange {
            catalog: Some(catalog.clone()),
            schema: None,
        });
    }
    if is_set {
        return None;
    }
    let has_object = matches!(object.as_str(), "SCHEMA" | "DATABASE" | "NAMESPACE")
        && !skip_trivia(after_object).is_empty();
    let names = take_names(if has_object { after_object } else { rest })?;
    match names.as_slice() {
        [schema] => Some(UseChange {
            catalog: None,
            schema: Some(schema.clone()),
        }),
        [catalog, schema] => Some(UseChange {
            catalog: Some(catalog.clone()),
            schema: Some(schema.clone()),
        }),
        _ => None,
    }
}

/// A leading word and what follows it, after blanks and comments.
fn take_word(text: &str) -> Option<(&str, &str)> {
    let text = skip_trivia(text);
    let end = text
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// Dotted names, bare or in backticks, that fill the whole of `text` (aside
/// from surrounding whitespace and SQL comments).
fn take_names(text: &str) -> Option<Vec<String>> {
    let mut rest = skip_trivia(text);
    let mut names = Vec::new();
    loop {
        if let Some(quoted) = rest.strip_prefix('`') {
            let mut name = String::new();
            let mut chars = quoted.char_indices().peekable();
            let end = loop {
                let (at, c) = chars.next()?;
                if c != '`' {
                    name.push(c);
                } else if matches!(chars.peek(), Some((_, '`'))) {
                    chars.next();
                    name.push('`');
                } else {
                    break at + 1;
                }
            };
            names.push(name);
            rest = skip_trivia(&quoted[end..]);
        } else {
            let (name, after) = take_word(rest)?;
            names.push(name.to_string());
            rest = skip_trivia(after);
        }
        if rest.is_empty() {
            return Some(names);
        }
        rest = skip_trivia(rest.strip_prefix('.')?);
    }
}

async fn apply_use(
    client: &DatabricksClient,
    target: &mut Target,
    change: UseChange,
    sink: &mut Sink<'_, '_>,
) -> StudioResult<()> {
    let catalog = change.catalog.as_deref().or(target.catalog.as_deref());
    let path: Vec<&str> = catalog
        .into_iter()
        .chain(change.schema.as_deref())
        .collect();
    // Without a catalog the server's own default applies, which only the
    // server can check.
    if catalog.is_some() && catalog::exists(&client.api, &path).await == Some(false) {
        return Err(StudioError::ObjectNotFound(path.join(".")));
    }
    if let Some(catalog) = change.catalog {
        if target.catalog.as_deref() != Some(catalog.as_str()) {
            sink.catalog_changed(&catalog)?;
        }
        target.catalog = Some(catalog);
        target.schema = None;
    }
    if let Some(schema) = change.schema {
        sink.message(format!("Using schema {schema} for this tab."))?;
        target.schema = Some(schema);
    }
    // Persist the updated catalog and schema on the client and in the per-tab
    // session store so subsequent runs (and reconnects) in the same tab keep them.
    *client.target.lock() = target.clone();
    if let Some(key) = &client.session {
        remember_session(key, &client.origin, target);
    }
    sink.no_rows()
}

/// Whether the statement's only effect is on a session, which the API drops
/// as soon as the statement ends.
fn leaves_session_state(unit: &str) -> bool {
    let words: Vec<String> = strip_leading_trivia(unit, LexEngine::Databricks)
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .take(4)
        .map(str::to_ascii_uppercase)
        .collect();
    match words.first().map(String::as_str) {
        Some("SET") => words.get(1).map(String::as_str) != Some("TAG"),
        Some("RESET" | "DECLARE") => true,
        Some("CREATE") => words.iter().any(|w| w == "TEMP" || w == "TEMPORARY"),
        _ => false,
    }
}

/// Per-statement figures of a run. Only what the server reported, or SQLLY
/// measured, is filled in.
async fn statistics(
    client: &DatabricksClient,
    report: &Report,
    warehouse: Option<String>,
) -> Vec<ServerStatistics> {
    if report.statements.is_empty() {
        return Vec::new();
    }
    let ids: Vec<String> = report.statements.iter().map(|s| s.id.clone()).collect();
    let entries = if ids.len() <= MAX_STATISTICS_STATEMENTS {
        tokio::time::timeout(STATISTICS_PATIENCE, history(client, &ids))
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    report
        .statements
        .iter()
        .enumerate()
        .map(|(i, stmt)| {
            let mut stats = entries
                .as_ref()
                .and_then(|list| list.get(i))
                .map(api::statement_statistics)
                .unwrap_or_default();
            stats.request_id = Some(stmt.id.clone());
            stats.client_duration_ms = Some(stmt.client_duration_ms);
            stats.compute_name = warehouse.clone();
            stats.result_rows = stats.result_rows.or(stmt.rows);
            stats.result_bytes = stmt.bytes;
            stats
        })
        .collect()
}

async fn history(client: &DatabricksClient, ids: &[String]) -> Option<Vec<serde_json::Value>> {
    let mut query: Vec<(&str, String)> = vec![
        ("include_metrics", "true".to_string()),
        ("max_results", ids.len().to_string()),
    ];
    query.extend(ids.iter().map(|id| ("filter_by.statement_ids", id.clone())));
    loop {
        // Not `get`: a busy or forbidden history is not worth retrying.
        let reply = client
            .api
            .call(Verb::Get, api::QUERY_HISTORY, &query, None)
            .await
            .ok()?;
        let reply = api::parse_json(&reply).ok()?;
        if let Some(entries) = api::history_entries(&reply, ids) {
            return Some(entries);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Forgets the run however [`execute_on_client`] ends.
struct RunningGuard<'a>(&'a RunningSlot);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

/// Run a script on an open client, streaming results through the shared
/// driver contract (events on the bus, rows on the bounded channel).
///
/// Nothing is submitted when the profile's safety policy refuses the text,
/// when the script relies on a transaction, or when the warehouse is stopped
/// and may not be started ([`warehouse_start_required`]).
pub async fn execute_on_client(
    client: &DatabricksClient,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    if let Some(request) = CatalogRequest::parse(sql) {
        return stream_catalog(client, &request, events, rows_tx).await;
    }
    let script = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql)?;
    let units = prepare(&script)?;
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    *client.running.lock() = Some(Running {
        session: streamer.session_id().clone(),
        tracker: None,
    });
    let _running = RunningGuard(&client.running);

    let warehouse = if needs_warehouse(&units) {
        tokio::select! {
            biased;
            _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
            warehouse = ensure_warehouse(client) => warehouse?,
        }
    } else {
        None
    };
    let mut report = Report::default();
    let outcome = {
        let mut sink = Sink::Stream(&mut streamer);
        tokio::select! {
            biased;
            _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
            outcome = run_units(
                client,
                &script,
                &units,
                Delivery::ArrowLinks,
                &mut sink,
                &mut report,
            ) => outcome,
        }
    };
    if outcome.is_err() {
        // Rows that did arrive stay, so the message below them can say what
        // is missing.
        streamer.close_result_set().await?;
    }
    for stats in statistics(client, &report, warehouse).await {
        streamer.server_statistics(stats)?;
    }
    outcome?;
    streamer.finish().await
}

fn needs_warehouse(units: &[ExecUnit]) -> bool {
    units.iter().any(|unit| parse_use(&unit.text).is_none())
}

/// Split a script, refusing one that a session-less API would run wrongly.
fn prepare(script: &str) -> StudioResult<Vec<ExecUnit>> {
    if let Some(statement) = sqlly_intel::query::safety::databricks::transaction_statement(script) {
        return Err(StudioError::CapabilityNotSupportedMessage(
            DisplayMessage::new(
                "services.databricks.errors.no_transactions",
                format!(
                    "{statement} cannot work here: each statement runs in a session of its own and is saved at once, so nothing could be rolled back. Put the statements in one BEGIN ATOMIC … END script. Nothing was sent."
                ),
            )
            .with_arg("statement", statement),
        ));
    }
    Ok(execution_units(script, DatabaseType::Databricks))
}

async fn stream_catalog(
    client: &DatabricksClient,
    request: &CatalogRequest,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    let target = client.target();
    let scope = client.scope(&target);
    let answer = tokio::select! {
        biased;
        _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
        answer = catalog::answer(&scope, request) => answer?,
    };
    if let Some(notice) = answer.notice {
        streamer.message(notice.into_fallback())?;
    }
    streamer
        .begin_result_set(catalog_columns(&answer.columns))
        .await?;
    for row in answer.rows {
        if !streamer.push_row(row).await? {
            break;
        }
    }
    streamer.finish().await
}

fn catalog_columns(names: &[String]) -> Vec<ResultColumn> {
    names
        .iter()
        .map(|name| ResultColumn {
            name: name.clone(),
            data_type: "string".to_string(),
            nullable: true,
        })
        .collect()
}

/// Materialized read of the first result set, without the safety policy.
/// Catalog requests need no warehouse; any other text is held to the same
/// consent as a run.
pub async fn query_rows_on_client(
    client: &DatabricksClient,
    sql: &str,
) -> StudioResult<MaterializedResultSet> {
    let work = async {
        if let Some(request) = CatalogRequest::parse(sql) {
            let target = client.target();
            let answer = catalog::answer(&client.scope(&target), &request).await?;
            return Ok(MaterializedResultSet {
                columns: catalog_columns(&answer.columns),
                rows: answer.rows,
            });
        }
        let units = prepare(sql)?;
        if needs_warehouse(&units) {
            ensure_warehouse(client).await?;
        }
        let mut set = None;
        let mut sink = Sink::Collect {
            set: &mut set,
            is_first: true,
        };
        let mut report = Report::default();
        run_units(
            client,
            sql,
            &units,
            Delivery::InlineJson,
            &mut sink,
            &mut report,
        )
        .await?;
        Ok(set.unwrap_or_default())
    };
    tokio::select! {
        biased;
        _ = client.cancel.cancelled() => Err(StudioError::QueryCancelled),
        outcome = work => outcome,
    }
}

/// Server-side cancellation handle for a [`DatabricksClient`].
#[derive(Clone)]
pub struct DatabricksCancelHandle {
    api: Api,
    running: RunningSlot,
    cancel: CancellationToken,
}

impl DatabricksCancelHandle {
    /// The session the running script streams into, for the cancel message.
    pub fn running_session(&self) -> Option<SessionId> {
        self.running.lock().as_ref().map(|r| r.session.clone())
    }

    /// Cancel: the statement is claimed and the driver loop released at once;
    /// the returned future cancels on the server and asks whether it worked.
    pub fn cancel(self) -> impl std::future::Future<Output = CancelOutcome> + Send + 'static {
        let tracker = self
            .running
            .lock()
            .as_ref()
            .and_then(|r| r.tracker.clone())
            // Claimed before the loop is released, so the loop's own cleanup
            // does not send a second cancel.
            .filter(|tracker| tracker.claim());
        self.cancel.cancel();
        async move {
            match tracker {
                Some(tracker) => statement::cancel(&self.api, &tracker).await,
                None => CancelOutcome::Idle,
            }
        }
    }
}

/// Obtain a cancellation handle for the client.
pub fn cancel_handle(client: &DatabricksClient) -> DatabricksCancelHandle {
    DatabricksCancelHandle {
        api: client.api.clone(),
        running: Arc::clone(&client.running),
        cancel: client.cancel.clone(),
    }
}

/// Publish a cancel outcome into the run's Messages (the producer that owned
/// the streamer is gone by then; the bus outlives it while this holds a
/// sender).
pub fn publish_cancel_outcome(
    events: &EventBus,
    session: Option<SessionId>,
    outcome: &CancelOutcome,
) {
    if let (Some(session_id), Some(message)) = (session, outcome.message()) {
        let _ = events.publish(EventPayload::Message {
            session_id,
            text: message.into_fallback(),
        });
    }
}

/// The connection service's view of the driver.
#[derive(Debug, Clone, Copy, Default)]
pub struct DatabricksTransport;

impl DatabricksTransport {
    pub fn new() -> Self {
        Self
    }
}

async fn within<T>(
    profile: &ConnectionProfile,
    client: &DatabricksClient,
    work: impl Future<Output = StudioResult<T>>,
) -> StudioResult<T> {
    let limit = profile.timeout();
    tokio::time::timeout(limit, work).await.unwrap_or_else(|_| {
        Err(StudioError::Connection(format!(
            "timed out connecting to {} after {limit:?}",
            client.base_url()
        )))
    })
}

#[async_trait::async_trait]
impl SqlTransport for DatabricksTransport {
    /// Succeeds when the sign-in works and the warehouse exists. A stopped
    /// warehouse passes: the test must not start it.
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let client = open_client(profile).await?;
        test_client(profile, &client).await
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let client = open_client(profile).await?;
        list_catalogs(&client).await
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

/// The connection test on an open client.
pub async fn test_client(
    profile: &ConnectionProfile,
    client: &DatabricksClient,
) -> StudioResult<()> {
    within(profile, client, async {
        if client.target().warehouse_id.is_empty() {
            return list_catalogs(client).await.map(drop);
        }
        let warehouse = warehouse_status(client).await?;
        match warehouse.state {
            WarehouseState::Deleting | WarehouseState::Deleted => {
                Err(warehouse_gone(&warehouse.id))
            }
            _ => Ok(()),
        }
    })
    .await
}

/// The catalogs the user may see.
pub async fn list_catalogs(client: &DatabricksClient) -> StudioResult<Vec<DatabaseSummary>> {
    let names = catalog::catalog_names(&client.api)
        .await
        .map_err(CallError::into_studio)?;
    Ok(names
        .into_iter()
        .map(|name| DatabaseSummary {
            name,
            state: "ONLINE".to_string(),
            compatibility_level: None,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(catalog: Option<&str>, schema: Option<&str>) -> Option<UseChange> {
        Some(UseChange {
            catalog: catalog.map(str::to_string),
            schema: schema.map(str::to_string),
        })
    }

    #[test]
    fn use_statements_are_read_like_the_server_reads_them() {
        for (sql, expected) in [
            ("USE CATALOG main", change(Some("main"), None)),
            ("set catalog `my cat`", change(Some("my cat"), None)),
            ("USE sales", change(None, Some("sales"))),
            ("use schema sales", change(None, Some("sales"))),
            (
                "-- pick\nUSE DATABASE main . `a``b`",
                change(Some("main"), Some("a`b")),
            ),
            ("USE main.sales -- dev", change(Some("main"), Some("sales"))),
            (
                "USE main.sales /* prod */",
                change(Some("main"), Some("sales")),
            ),
            (
                "USE /* pick */ CATALOG main -- env",
                change(Some("main"), None),
            ),
            (
                "USE catalog -- schema named catalog",
                change(None, Some("catalog")),
            ),
            ("USE main.sales /* unterminated", None),
            ("USE catalog", change(None, Some("catalog"))),
            ("USE IDENTIFIER('x')", None),
            ("USE a.b.c", None),
            ("USE CATALOG a.b", None),
            ("SET x = 1", None),
            ("SELECT 1", None),
        ] {
            assert_eq!(parse_use(sql), expected, "{sql}");
        }
    }

    #[test]
    fn statements_that_only_touch_the_session_are_noticed() {
        for sql in [
            "SET x = 1",
            "DECLARE x INT",
            "CREATE OR REPLACE TEMP VIEW v AS SELECT 1",
        ] {
            assert!(leaves_session_state(sql), "{sql}");
        }
        for sql in ["SELECT 1", "CREATE TABLE t (a INT)", "SET TAG ON TABLE t x"] {
            assert!(!leaves_session_state(sql), "{sql}");
        }
    }

    #[test]
    fn the_start_question_can_be_told_from_other_errors() {
        let error = start_question("w1", "Shared", "STOPPED");
        assert_eq!(
            warehouse_start_required(&error),
            Some(WarehouseStart {
                warehouse_id: "w1".into(),
                warehouse: "Shared".into(),
                state: "STOPPED".into(),
            })
        );
        assert_eq!(warehouse_start_required(&StudioError::QueryCancelled), None);
        assert_eq!(warehouse_start_required(&warehouse_gone("w1")), None);
    }

    #[test]
    fn session_store_remembers_use_context_per_connection_and_tab() {
        let key_a = SessionKey {
            connection: ConnectionId::new(),
            tab: "tab-a".into(),
        };
        let key_b = SessionKey {
            tab: "tab-b".into(),
            ..key_a.clone()
        };
        let origin = Target {
            warehouse_id: "w1".into(),
            catalog: Some("main".into()),
            schema: Some("default".into()),
        };
        let moved = Target {
            warehouse_id: "w1".into(),
            catalog: Some("analytics".into()),
            schema: Some("mart".into()),
        };

        assert_eq!(recall_session(&key_a, origin.clone()), origin);
        remember_session(&key_a, &origin, &moved);

        // Same tab recalls the moved catalog and schema across reconnects.
        assert_eq!(recall_session(&key_a, origin.clone()), moved);
        // Other tab on the same connection keeps its profile default.
        assert_eq!(recall_session(&key_b, origin.clone()), origin);
        // If the user switches the profile catalog picker to another catalog,
        // the profile choice wins instead of carrying the old schema.
        let picked = Target {
            warehouse_id: "w1".into(),
            catalog: Some("staging".into()),
            schema: Some("default".into()),
        };
        assert_eq!(recall_session(&key_a, picked.clone()), picked);

        forget_session(&key_a);
        assert_eq!(recall_session(&key_a, origin.clone()), origin);
    }
}

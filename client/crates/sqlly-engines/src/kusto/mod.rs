//! # Azure Data Explorer (Kusto) driver
//!
//! Azure Data Explorer clusters and Microsoft Fabric KQL databases over the
//! Kusto REST API, in the other drivers' shape: [`open_client`] /
//! [`execute_on_client`] for the streaming query path, [`query_rows_on_client`]
//! for small materialized reads, [`cancel_handle`] for Cancel, and
//! [`KustoTransport`] implementing `crate::driver::SqlTransport`.
//!
//! Queries are `POST {cluster}/v2/rest/query` with `{"db", "csl",
//! "properties"}`; text whose first significant token is `.` is a
//! management command and goes to `POST {cluster}/v1/rest/mgmt`. Every
//! request carries `x-ms-client-request-id: SQLLY.Query;<uuid>` (or
//! `SQLLY.Command;…`) and `x-ms-app: SQLLY`. The v2 body is read as it
//! arrives: [`frames::FrameReader`] splits it into frames and rows and
//! [`decode::V2Decoder`] turns them into result sets, rows, warnings,
//! visualization requests and the `QueryResourceConsumption` statistics,
//! which reach the profiler as [`sqlly_core::ServerStatistics`].
//!
//! Sign-in is a Microsoft Entra bearer token for the cluster's own audience
//! (`https://<cluster>/.default`), minted by the app and stamped on the
//! profile's runtime-only `runtime_entra_access_token`; one-shot CLI runs
//! may set `SQLLY_ENTRA_TOKEN_<HOST>`, `SQLLY_ENTRA_ACCESS_TOKEN` or
//! `SQLLY_KUSTO_TOKEN`. A token is only ever sent to an address
//! [`sqlly_core::KustoEndpoint`] accepts as a Kusto service host; a loopback
//! emulator is reached without one.
//!
//! Cancel releases the response at once and sends `.cancel query
//! "<request id>"` to the management endpoint; the Messages tab then says
//! whether the cluster confirmed it or only SQLLY stopped listening.

#![forbid(unsafe_code)]

pub mod decode;
pub mod format;
pub mod frames;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::json;
use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseSummary, EventBus, EventPayload,
    KustoEndpoint, MaterializedResultSet, ResultColumn, RowSender, SecretProvider, SecretRef,
    SessionId, StudioError, StudioResult,
};
use sqlly_intel::metadata::kusto_dialect::{KUSTO_CURRENT_DATABASE_PLACEHOLDER, kql_name};
use tokio_util::sync::CancellationToken;

use crate::driver::QueryStreamer;
pub use crate::driver::{ConnectionService, SqlTransport};
use decode::{Decoded, V2Decoder};
use format::{
    KustoColumn, V1Table, http_error_text, is_authentication_status, is_forbidden_status,
    parse_resource_consumption, parse_v1_response, v1_primary_tables,
};
use frames::FrameReader;

/// The database commands run against when the profile names none (the
/// service's own default for cluster-level commands).
pub const DEFAULT_DATABASE: &str = "NetDefaultDB";

/// The text the server-details probe sends for the capability checklist.
/// It starts with `.show` so every read-only gate lets it through; the
/// driver answers it itself (see [`probe_capabilities`]).
pub const CAPABILITY_PROBE: &str = ".show sqlly-capabilities";

/// How long a connection may sit with no bytes arriving before it counts as
/// dead. Above the service's one-hour ceiling for `servertimeout`, so a slow
/// query is never cut off, while a half-open connection still ends.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(65 * 60);

/// The longest a materialized read (catalog query, probe) waits when the
/// profile sets no statement timeout: the service's own ceiling for a
/// management command, plus a margin for the reply to travel.
const DEFAULT_COLLECT_TIMEOUT: Duration = Duration::from_secs(10 * 60 + 30);

/// Margin added to the profile's statement timeout for a materialized read,
/// so the service's own timeout error arrives before the client gives up.
const COLLECT_TIMEOUT_GRACE: Duration = Duration::from_secs(30);

/// The whole `.cancel query` exchange (request and reply body) gets this long.
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Largest body read whole: a v1 management reply or a materialized v2
/// read. Past it the request fails rather than exhausting memory.
pub const MAX_BUFFERED_BODY_BYTES: usize = 256 * 1024 * 1024;

/// Largest error body kept; the rest is dropped (it is only shown as text).
const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;

/// HTTP clients kept for reuse, so repeated catalog reads share one
/// connection pool instead of paying a TLS handshake each.
const MAX_CACHED_HTTP_CLIENTS: usize = 16;

/// What the driver is running right now, for Cancel.
#[derive(Debug, Clone)]
struct Running {
    request_id: String,
    database: String,
    session_id: SessionId,
}

/// A Kusto "connection": an HTTP client, the validated cluster address, the
/// database and the bearer token. Nothing is held open between requests.
pub struct KustoClient {
    http: reqwest::Client,
    endpoint: KustoEndpoint,
    database: Option<String>,
    token: Option<String>,
    server_timeout: Option<Duration>,
    running: Arc<parking_lot::Mutex<Option<Running>>>,
    cancel: CancellationToken,
}

impl KustoClient {
    /// The cluster's base URL (`https://help.kusto.windows.net`).
    pub fn base_url(&self) -> &str {
        &self.endpoint.base_url
    }

    /// The database requests run against.
    pub fn database(&self) -> &str {
        self.database.as_deref().unwrap_or(DEFAULT_DATABASE)
    }

    fn request(
        &self,
        path: &str,
        request_id: &str,
        body: serde_json::Value,
    ) -> reqwest::RequestBuilder {
        send_builder(
            &self.http,
            &self.endpoint,
            self.token.as_deref(),
            path,
            request_id,
            body,
        )
    }

    fn body(&self, csl: &str, database: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut options = serde_json::Map::new();
        if let Some(timeout) = self.server_timeout {
            options.insert("servertimeout".to_string(), json!(format_timespan(timeout)));
        }
        if let serde_json::Value::Object(extra) = extra {
            options.extend(extra);
        }
        json!({
            "db": database,
            "csl": csl,
            "properties": { "Options": options },
        })
    }
}

fn send_builder(
    http: &reqwest::Client,
    endpoint: &KustoEndpoint,
    token: Option<&str>,
    path: &str,
    request_id: &str,
    body: serde_json::Value,
) -> reqwest::RequestBuilder {
    let mut request = http
        .post(format!("{}{path}", endpoint.base_url))
        .header("Accept", "application/json")
        .header("Content-Type", "application/json; charset=utf-8")
        .header("x-ms-client-request-id", request_id)
        .header("x-ms-app", "SQLLY")
        .header(
            "x-ms-client-version",
            concat!("SQLLY.Rust:", env!("CARGO_PKG_VERSION")),
        )
        .body(body.to_string());
    // The endpoint was validated when the client was opened; the check is
    // repeated here so no code path can attach a token to anything else.
    if let Some(token) = token
        && endpoint.accepts_token()
    {
        request = request.bearer_auth(token);
    }
    request
}

/// `hh:mm:ss` (with a day part past 24 h), the form Kusto's timeout options take.
fn format_timespan(duration: Duration) -> String {
    let total = duration.as_secs();
    let (days, rem) = (total / 86_400, total % 86_400);
    let text = format!("{:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60);
    if days > 0 {
        format!("{days}.{text}")
    } else {
        text
    }
}

fn new_request_id(kind: &str) -> String {
    format!("SQLLY.{kind};{}", uuid::Uuid::new_v4())
}

/// Whether `text` is a management command (first significant token `.`).
pub fn is_management_command(text: &str) -> bool {
    sqlly_lang::kql::pipeline::is_management_command(text)
}

/// The environment variables a Kusto sign-in falls back to for `host`, most
/// specific first: `SQLLY_ENTRA_TOKEN_<HOST>` (the host upper-cased, every
/// other character `_`), then `SQLLY_ENTRA_ACCESS_TOKEN`, then
/// `SQLLY_KUSTO_TOKEN`.
pub fn token_env_variables(host: &str) -> [String; 3] {
    [
        format!(
            "SQLLY_ENTRA_TOKEN_{}",
            host.chars()
                .map(|c| if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                })
                .collect::<String>()
        ),
        "SQLLY_ENTRA_ACCESS_TOKEN".to_string(),
        "SQLLY_KUSTO_TOKEN".to_string(),
    ]
}

/// The first of [`token_env_variables`] that holds a non-blank value, with
/// that value.
fn env_token(host: &str) -> Option<(String, String)> {
    env_token_from(host, |name| std::env::var(name).ok())
}

/// [`env_token`] over any variable lookup, so tests need not touch the
/// process environment.
fn env_token_from(host: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<(String, String)> {
    token_env_variables(host).into_iter().find_map(|name| {
        lookup(&name)
            .filter(|t| !t.trim().is_empty())
            .map(|t| (name, t))
    })
}

/// Whether the profile's own settings leave the token to the environment:
/// an empty Auth token, an empty SQL login, or an Entra sign-in with no
/// minted token yet.
fn defers_to_env(profile: &ConnectionProfile) -> bool {
    match &profile.authentication {
        AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode => profile
            .runtime_entra_access_token
            .as_deref()
            .is_none_or(|t| t.trim().is_empty()),
        AuthenticationType::AuthToken { secret_ref } => {
            secret_ref.key.is_empty() && secret_ref.provider == SecretProvider::InMemory
        }
        AuthenticationType::SqlLogin {
            username,
            secret_ref,
        } => {
            username.trim().is_empty()
                && secret_ref.key.is_empty()
                && secret_ref.provider == SecretProvider::InMemory
        }
        _ => false,
    }
}

/// The name of the environment variable that will supply this profile's
/// token, when the profile carries none of its own and one is set. Lets the
/// UI say where a sign-in came from. Never returns the token.
pub fn token_env_fallback(profile: &ConnectionProfile) -> Option<String> {
    token_env_fallback_from(profile, |name| std::env::var(name).ok())
}

fn token_env_fallback_from(
    profile: &ConnectionProfile,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if !defers_to_env(profile) {
        return None;
    }
    token_env_variable_from(&profile.server, lookup)
}

/// The name of the set environment variable a blank token field would sign
/// in with for the cluster at `server`, or `None` when none is set (or the
/// address is a local emulator, which needs no token).
pub fn token_env_variable_for(server: &str) -> Option<String> {
    token_env_variable_from(server, |name| std::env::var(name).ok())
}

fn token_env_variable_from(
    server: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let endpoint = KustoEndpoint::parse(server).ok()?;
    if endpoint.local {
        return None;
    }
    env_token_from(&endpoint.host, lookup).map(|(name, _)| name)
}

/// The bearer token for the profile, or `None` for the local emulator.
fn access_token(
    profile: &ConnectionProfile,
    endpoint: &KustoEndpoint,
) -> StudioResult<Option<String>> {
    if endpoint.local {
        return Ok(None);
    }
    // `defers_to_env` is the single statement of when the environment
    // supplies the token; the UI's "signed in from $VAR" hint reads it too.
    let token = if defers_to_env(profile) {
        env_token(&endpoint.host).map(|(_, token)| token)
    } else {
        match &profile.authentication {
            AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode => {
                profile.runtime_entra_access_token.clone()
            }
            AuthenticationType::AuthToken { secret_ref } => Some(secret_ref.resolve()?),
            _ => {
                return Err(StudioError::InvalidProfileMessage(
                    sqlly_core::DisplayMessage::new(
                        "services.errors.kusto_entra_required",
                        "Azure Data Explorer connections sign in with a Microsoft Entra account",
                    ),
                ));
            }
        }
    };
    match token {
        Some(token) => Ok(Some(token.trim().to_string())),
        None => Err(StudioError::AuthenticationMessage(
            sqlly_core::DisplayMessage::new(
                "services.errors.kusto_no_entra_sign_in",
                format!(
                    "No Microsoft Entra sign-in for {}: choose a Microsoft Entra account for this connection and connect again",
                    endpoint.host
                ),
            )
            .with_arg("host", &endpoint.host),
        )),
    }
}

/// What makes two profiles share an HTTP client: where it connects, how
/// long it waits to connect, and the extra CA it trusts.
#[derive(Clone, PartialEq, Eq, Hash)]
struct HttpClientKey {
    base_url: String,
    connect_timeout: Duration,
    ca_file: Option<std::path::PathBuf>,
    /// The CA file's modification time, so an edited file is re-read.
    ca_modified: Option<std::time::SystemTime>,
}

fn http_clients() -> &'static parking_lot::Mutex<HashMap<HttpClientKey, reqwest::Client>> {
    static CLIENTS: std::sync::OnceLock<
        parking_lot::Mutex<HashMap<HttpClientKey, reqwest::Client>>,
    > = std::sync::OnceLock::new();
    CLIENTS.get_or_init(Default::default)
}

/// The shared HTTP client for the profile's cluster, built on first use.
/// `reqwest::Client` is a handle to a connection pool, so reusing it keeps
/// the TLS session to the cluster open across catalog reads and probes.
/// Tokens are never part of the client: each request carries its own.
fn http_client(
    profile: &ConnectionProfile,
    endpoint: &KustoEndpoint,
) -> StudioResult<reqwest::Client> {
    let ca_file = profile.tls_ca_file.clone();
    let key = HttpClientKey {
        base_url: endpoint.base_url.clone(),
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
    // reqwest is built without a crypto provider of its own: hand it the
    // same ring-backed rustls config the other HTTP drivers use, always
    // verifying the certificate (Kusto endpoints have public ones).
    let tls = crate::pg::rustls_config(profile, sqlly_core::TlsMode::VerifyFull)?;
    let mut builder = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(key.connect_timeout)
        .read_timeout(READ_IDLE_TIMEOUT)
        // A redirect would re-send the query text to another host; the
        // service never needs one, so none is followed.
        .redirect(reqwest::redirect::Policy::none());
    if endpoint.local {
        // A loopback emulator is never reached through a system proxy.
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

/// Open a client for the profile. Validates the cluster address and
/// resolves the token; nothing is sent until the first request (HTTP keeps
/// no session), so sign-in and permission problems surface there.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<KustoClient> {
    let endpoint = KustoEndpoint::parse(&profile.server)
        .map_err(|e| StudioError::InvalidProfile(e.to_string()))?;
    let token = access_token(profile, &endpoint)?;
    let http = http_client(profile, &endpoint)?;
    let database = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| endpoint.database_from_path.clone());
    Ok(KustoClient {
        http,
        endpoint,
        database,
        token,
        server_timeout: profile.statement_timeout(),
        running: Arc::new(parking_lot::Mutex::new(None)),
        cancel: CancellationToken::new(),
    })
}

fn transport_error(client: &KustoClient, error: reqwest::Error) -> StudioError {
    if error.is_timeout() {
        return StudioError::Connection(format!(
            "timed out talking to {}: {error}",
            client.endpoint.base_url
        ));
    }
    if error.is_connect() || error.is_request() {
        return StudioError::Connection(format!(
            "cannot reach {}: {error}",
            client.endpoint.base_url
        ));
    }
    StudioError::QueryExecution(format!("the cluster's response ended early: {error}"))
}

fn response_error(status: u16, body: &str) -> StudioError {
    let text = http_error_text(status, body);
    if is_authentication_status(status) {
        StudioError::Authentication(format!(
            "the cluster refused the sign-in (HTTP 401): {text}"
        ))
    } else if is_forbidden_status(status) {
        StudioError::PermissionDenied(text)
    } else {
        StudioError::QueryExecution(text)
    }
}

/// The text as it is judged, routed and sent: trimmed, SQLLY's `-- sqlly`
/// directive lines turned into KQL comments and invisible characters
/// blanked ([`sqlly_lang::kql::directives::normalize`]), and the catalog
/// placeholder resolved. The safety policy, the query/command routing and
/// the request body all read this one string, so what is checked is what
/// the cluster receives.
fn wire_text(text: &str, database: &str) -> String {
    let normalized = sqlly_lang::kql::directives::normalize(text);
    resolve_placeholder(normalized.trim(), database)
}

/// A response body too large to hold in memory.
fn too_large_error(limit: usize) -> StudioError {
    let megabytes = (limit / (1024 * 1024)).to_string();
    StudioError::QueryExecutionMessage(
        sqlly_core::DisplayMessage::new(
            "services.errors.kusto_response_too_large",
            format!(
                "The cluster's reply is larger than SQLLY reads in one piece ({megabytes} MB). Narrow the query or command (add a filter, or `| take`) and run it again."
            ),
        )
        .with_arg("megabytes", megabytes),
    )
}

fn decode_error(error: decode::DecodeError) -> StudioError {
    match error {
        decode::DecodeError::Malformed(text) => StudioError::QueryExecution(text),
        decode::DecodeError::Progressive => {
            StudioError::QueryExecutionMessage(sqlly_core::DisplayMessage::new(
                "services.errors.kusto_progressive_unsupported",
                "The cluster sent progressive results, which SQLLY does not read. Remove `set results_progressive_enabled` from the query and run it again.",
            ))
        }
        decode::DecodeError::TooLarge(limit) => too_large_error(limit),
    }
}

/// Read a body whole, failing once it passes `limit` bytes.
async fn read_capped(
    client: &KustoClient,
    response: reqwest::Response,
    limit: usize,
) -> StudioResult<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large_error(limit));
    }
    let stream = response.bytes_stream();
    tokio::pin!(stream);
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport_error(client, e))?;
        if body.len() + chunk.len() > limit {
            return Err(too_large_error(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The text of an error reply, cut at [`MAX_ERROR_BODY_BYTES`]. A body that
/// cannot be read is an empty one: the status code still names the failure.
async fn error_body(response: reqwest::Response) -> String {
    let stream = response.bytes_stream();
    tokio::pin!(stream);
    let mut body = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let room = MAX_ERROR_BODY_BYTES - body.len();
        body.extend_from_slice(&chunk[..chunk.len().min(room)]);
        if body.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Replace the catalog queries' current-database placeholder.
fn resolve_placeholder(text: &str, database: &str) -> String {
    if text.contains(KUSTO_CURRENT_DATABASE_PLACEHOLDER) {
        text.replace(KUSTO_CURRENT_DATABASE_PLACEHOLDER, &kql_name(database))
    } else {
        text.to_string()
    }
}

/// Everything one request produced, for the materialized helpers.
#[derive(Debug, Default)]
pub struct Collected {
    pub tables: Vec<(Vec<KustoColumn>, Vec<Vec<CellValue>>)>,
    pub warnings: Vec<String>,
    pub statistics: Option<sqlly_core::ServerStatistics>,
}

/// Run one request and read its whole response: v1 for management
/// commands, v2 for queries. Errors (including partial failures) fail it.
///
/// Bounded three ways: the client's cancel token releases it, it gives up
/// after the profile's statement timeout (plus a margin) so a connection
/// that died mid-reply cannot hold a catalog read forever, and a reply
/// larger than [`MAX_BUFFERED_BODY_BYTES`] fails instead of being buffered.
pub async fn collect_on_client(client: &KustoClient, text: &str) -> StudioResult<Collected> {
    let deadline = client
        .server_timeout
        .map_or(DEFAULT_COLLECT_TIMEOUT, |t| t + COLLECT_TIMEOUT_GRACE);
    tokio::select! {
        biased;
        _ = client.cancel.cancelled() => Err(StudioError::QueryCancelled),
        outcome = tokio::time::timeout(deadline, collect_unbounded(client, text)) => {
            outcome.unwrap_or_else(|_| {
                Err(StudioError::Connection(format!(
                    "timed out talking to {} after {deadline:?}",
                    client.endpoint.base_url
                )))
            })
        }
    }
}

async fn collect_unbounded(client: &KustoClient, text: &str) -> StudioResult<Collected> {
    let database = client.database().to_string();
    let text = wire_text(text, &database);
    let command = is_management_command(&text);
    let request_id = new_request_id(if command { "Command" } else { "Query" });
    let path = if command {
        "/v1/rest/mgmt"
    } else {
        "/v2/rest/query"
    };
    let response = client
        .request(path, &request_id, client.body(&text, &database, json!({})))
        .send()
        .await
        .map_err(|e| transport_error(client, e))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(response_error(status, &error_body(response).await));
    }
    let body = read_capped(client, response, MAX_BUFFERED_BODY_BYTES).await?;
    let mut collected = Collected::default();
    if command {
        let tables = parse_v1_response(&body).map_err(StudioError::QueryExecution)?;
        for table in v1_primary_tables(tables) {
            collected.tables.push((table.columns, table.rows));
        }
        return Ok(collected);
    }
    let mut errors = Vec::new();
    for event in decode::decode_all(&body).map_err(decode_error)? {
        match event {
            Decoded::BeginPrimary { columns, .. } => collected.tables.push((columns, Vec::new())),
            Decoded::Row(cells) => {
                if let Some((_, rows)) = collected.tables.last_mut() {
                    rows.push(cells);
                }
            }
            Decoded::Warning(text) => collected.warnings.push(text),
            Decoded::ResourceConsumption(raw) => {
                let mut stats = parse_resource_consumption(&raw);
                stats.request_id = Some(request_id.clone());
                collected.statistics = Some(stats);
            }
            Decoded::InlineError(text) => errors.push(text),
            Decoded::Completion {
                has_errors, error, ..
            } => {
                if has_errors && let Some(error) = error {
                    errors.push(error);
                } else if has_errors && errors.is_empty() {
                    errors.push("the query completed with errors".to_string());
                }
            }
            Decoded::Visualization { .. } => {}
        }
    }
    if !errors.is_empty() {
        return Err(StudioError::QueryExecution(errors.join("\n")));
    }
    Ok(collected)
}

/// Materialized read of one request's first result table, no safety
/// policy (catalog probes).
pub async fn query_rows_on_client(
    client: &KustoClient,
    text: &str,
) -> StudioResult<MaterializedResultSet> {
    let collected = collect_on_client(client, text).await?;
    Ok(collected
        .tables
        .into_iter()
        .next()
        .map(|(columns, rows)| MaterializedResultSet {
            columns: columns.iter().map(KustoColumn::to_result_column).collect(),
            rows,
        })
        .unwrap_or_default())
}

/// Server-side cancellation handle for a [`KustoClient`].
#[derive(Clone)]
pub struct KustoCancelHandle {
    http: reqwest::Client,
    endpoint: KustoEndpoint,
    token: Option<String>,
    running: Arc<parking_lot::Mutex<Option<Running>>>,
    cancel: CancellationToken,
}

/// What a cancel request achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// Nothing was running.
    Idle,
    /// The cluster accepted `.cancel query` for the request.
    ServerConfirmed { request_id: String },
    /// SQLLY stopped reading, but the cluster did not confirm the cancel
    /// (the query may still finish there).
    ClientOnly { request_id: String, reason: String },
}

impl CancelOutcome {
    /// The Messages-tab text for the outcome.
    pub fn message(&self) -> Option<String> {
        match self {
            CancelOutcome::Idle => None,
            CancelOutcome::ServerConfirmed { request_id } => Some(format!(
                "Cancelled: SQLLY stopped reading results and the cluster confirmed the cancellation of request {request_id}."
            )),
            CancelOutcome::ClientOnly { request_id, reason } => Some(format!(
                "Stopped: SQLLY stopped reading results, but the cluster did not confirm the cancellation of request {request_id}, so it may still finish there ({reason})."
            )),
        }
    }
}

impl KustoCancelHandle {
    /// The session the running request streams into, for the cancel
    /// message.
    pub fn running_session(&self) -> Option<SessionId> {
        self.running.lock().as_ref().map(|r| r.session_id.clone())
    }

    /// Cancel: the running request is captured and the driver loop released
    /// synchronously; the returned future sends `.cancel query`.
    pub fn cancel(self) -> impl std::future::Future<Output = CancelOutcome> + Send + 'static {
        let running = self.running.lock().clone();
        self.cancel.cancel();
        async move {
            let Some(running) = running else {
                return CancelOutcome::Idle;
            };
            let csl = format!(
                ".cancel query {}",
                sqlly_intel::metadata::kusto_dialect::kql_string(&running.request_id)
            );
            let body =
                json!({ "db": running.database, "csl": csl, "properties": { "Options": {} } });
            let send = send_builder(
                &self.http,
                &self.endpoint,
                self.token.as_deref(),
                "/v1/rest/mgmt",
                &new_request_id("Cancel"),
                body,
            )
            .send();
            let request_id = running.request_id.clone();
            // The reply's body is read inside the same deadline: the task
            // that awaits this holds a bus sender, so a stalled body must
            // not keep the cancelled run from settling.
            let exchange = async {
                let response = send.await.map_err(|error| error.to_string())?;
                if response.status().is_success() {
                    return Ok(());
                }
                let status = response.status().as_u16();
                Err(http_error_text(status, &error_body(response).await))
            };
            match tokio::time::timeout(CANCEL_TIMEOUT, exchange).await {
                Ok(Ok(())) => CancelOutcome::ServerConfirmed { request_id },
                Ok(Err(reason)) => CancelOutcome::ClientOnly { request_id, reason },
                Err(_) => CancelOutcome::ClientOnly {
                    request_id,
                    reason: "the cancel request timed out".to_string(),
                },
            }
        }
    }
}

/// Obtain a cancellation handle for the client.
pub fn cancel_handle(client: &KustoClient) -> KustoCancelHandle {
    KustoCancelHandle {
        http: client.http.clone(),
        endpoint: client.endpoint.clone(),
        token: client.token.clone(),
        running: Arc::clone(&client.running),
        cancel: client.cancel.clone(),
    }
}

/// Publish a cancel outcome into the run's Messages (the producer that
/// owned the streamer is gone by then; the bus outlives it while this
/// holds a sender).
pub fn publish_cancel_outcome(
    events: &EventBus,
    session: Option<SessionId>,
    outcome: &CancelOutcome,
) {
    if let (Some(session_id), Some(text)) = (session, outcome.message()) {
        let _ = events.publish(EventPayload::Message { session_id, text });
    }
}

/// Run a script on an open client, streaming results through the shared
/// driver contract (events on the bus, rows on the bounded channel).
/// Applies the profile's safety policy first: read-only connections refuse
/// mutating management commands before anything is sent.
pub async fn execute_on_client(
    client: &KustoClient,
    profile: &ConnectionProfile,
    text: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    let database = client.database().to_string();
    let text = wire_text(text, &database);
    sqlly_intel::query::safety::apply_connection_policy_for(profile, &text)?;
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    if text == CAPABILITY_PROBE {
        let report = probe_capabilities(client).await?;
        streamer
            .begin_result_set(vec![
                text_column("capability"),
                text_column("state"),
                text_column("detail"),
            ])
            .await?;
        for (capability, state) in report.rows() {
            let detail = state.detail().unwrap_or_default().to_string();
            streamer
                .push_row(vec![
                    CellValue::String(capability.to_string()),
                    CellValue::String(state.code().to_string()),
                    CellValue::String(detail),
                ])
                .await?;
        }
        return streamer.finish().await;
    }
    let command = is_management_command(&text);
    let request_id = new_request_id(if command { "Command" } else { "Query" });
    *client.running.lock() = Some(Running {
        request_id: request_id.clone(),
        database: database.clone(),
        session_id: streamer.session_id().clone(),
    });
    let started = Instant::now();
    let outcome = if command {
        run_command(client, &text, &database, &request_id, &mut streamer).await
    } else {
        run_query(client, &text, &database, &request_id, &mut streamer).await
    };
    *client.running.lock() = None;
    let statistics = outcome?;
    if let Some(mut statistics) = statistics {
        statistics.request_id = Some(request_id);
        statistics.client_duration_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
        streamer.server_statistics(statistics)?;
    }
    streamer.finish().await
}

fn text_column(name: &str) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: "string".to_string(),
        nullable: false,
    }
}

async fn send_cancellable(
    client: &KustoClient,
    request: reqwest::RequestBuilder,
) -> StudioResult<reqwest::Response> {
    let send = request.send();
    tokio::select! {
        biased;
        _ = client.cancel.cancelled() => Err(StudioError::QueryCancelled),
        response = send => response.map_err(|e| transport_error(client, e)),
    }
}

/// A management command: one v1 request, read whole (command results are
/// catalog-sized), each table a result set. Returns the statistics stub
/// (request id and client time; the v1 endpoint reports no consumption).
async fn run_command(
    client: &KustoClient,
    text: &str,
    database: &str,
    request_id: &str,
    streamer: &mut QueryStreamer<'_>,
) -> StudioResult<Option<sqlly_core::ServerStatistics>> {
    let request = client.request(
        "/v1/rest/mgmt",
        request_id,
        client.body(text, database, json!({})),
    );
    let response = send_cancellable(client, request).await?;
    let status = response.status().as_u16();
    if status != 200 {
        let body = tokio::select! {
            biased;
            _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
            body = error_body(response) => body,
        };
        return Err(response_error(status, &body));
    }
    let body = tokio::select! {
        biased;
        _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
        body = read_capped(client, response, MAX_BUFFERED_BODY_BYTES) => body?,
    };
    let tables: Vec<V1Table> =
        v1_primary_tables(parse_v1_response(&body).map_err(StudioError::QueryExecution)?);
    if tables.is_empty() {
        streamer.statement_completed(0)?;
    }
    for table in tables {
        streamer
            .begin_result_set(
                table
                    .columns
                    .iter()
                    .map(KustoColumn::to_result_column)
                    .collect(),
            )
            .await?;
        for row in table.rows {
            if !streamer.push_row(row).await? {
                return Ok(None);
            }
        }
    }
    Ok(Some(sqlly_core::ServerStatistics::default()))
}

/// A query: one v2 request whose body is decoded as it streams.
async fn run_query(
    client: &KustoClient,
    text: &str,
    database: &str,
    request_id: &str,
    streamer: &mut QueryStreamer<'_>,
) -> StudioResult<Option<sqlly_core::ServerStatistics>> {
    let request = client.request(
        "/v2/rest/query",
        request_id,
        client.body(
            text,
            database,
            json!({ "results_progressive_enabled": false }),
        ),
    );
    let response = send_cancellable(client, request).await?;
    let status = response.status().as_u16();
    if status != 200 {
        let body = tokio::select! {
            biased;
            _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
            body = error_body(response) => body,
        };
        return Err(response_error(status, &body));
    }
    let stream = response.bytes_stream();
    tokio::pin!(stream);
    let mut reader = FrameReader::new();
    let mut decoder = V2Decoder::new();
    let mut state = QueryState::default();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
            chunk = stream.next() => chunk,
            _ = flush_deadline(streamer.pending_flush_deadline()) => {
                streamer.flush_now().await;
                continue;
            }
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|e| transport_error(client, e))?;
        let pieces = reader.push(&chunk);
        for piece in pieces {
            let decoded = decoder.decode(piece).map_err(decode_error)?;
            for event in decoded {
                if !state.apply(event, streamer).await? {
                    return Ok(None);
                }
            }
        }
        if let Some(limit) = reader.overflowed() {
            return Err(too_large_error(limit));
        }
    }
    if reader.is_incomplete() || !decoder.completed() {
        return Err(StudioError::QueryExecution(
            "the cluster's response ended before it was complete".to_string(),
        ));
    }
    state.finish(streamer)
}

/// Bookkeeping while a v2 response streams.
#[derive(Default)]
struct QueryState {
    /// Primary table id → result set index.
    table_index: HashMap<i64, usize>,
    /// Visualization requests seen before their table started.
    pending_visualizations: HashMap<i64, sqlly_core::ResultVisualization>,
    primary_tables: usize,
    errors: Vec<String>,
    cancelled_by_server: bool,
    statistics: Option<sqlly_core::ServerStatistics>,
}

impl QueryState {
    /// Apply one event; `Ok(false)` when the row consumer went away.
    async fn apply(
        &mut self,
        event: Decoded,
        streamer: &mut QueryStreamer<'_>,
    ) -> StudioResult<bool> {
        match event {
            Decoded::BeginPrimary {
                table_id, columns, ..
            } => {
                let index = streamer.next_result_set_index();
                streamer
                    .begin_result_set(columns.iter().map(KustoColumn::to_result_column).collect())
                    .await?;
                self.table_index.insert(table_id, index);
                self.primary_tables += 1;
                if let Some(visualization) = self.pending_visualizations.remove(&table_id) {
                    streamer.result_visualization(index, visualization)?;
                }
            }
            Decoded::Row(cells) => return streamer.push_row(cells).await,
            Decoded::Warning(text) => streamer.message(text)?,
            Decoded::Visualization {
                table_id,
                visualization,
            } => match self.table_index.get(&table_id) {
                Some(index) => streamer.result_visualization(*index, visualization)?,
                None => {
                    self.pending_visualizations.insert(table_id, visualization);
                }
            },
            Decoded::ResourceConsumption(raw) => {
                self.statistics = Some(parse_resource_consumption(&raw));
            }
            Decoded::InlineError(text) => {
                streamer.message(format!("Error: {text}"))?;
                self.errors.push(text);
            }
            Decoded::Completion {
                has_errors,
                cancelled,
                error,
            } => {
                self.cancelled_by_server = cancelled;
                if let Some(error) = error
                    && !self.errors.contains(&error)
                {
                    self.errors.push(error);
                } else if has_errors && self.errors.is_empty() {
                    self.errors
                        .push("the query completed with errors".to_string());
                }
            }
        }
        Ok(true)
    }

    /// Decide how the request ends: partial results stay, with the error in
    /// Messages; a failure with no results at all is an error.
    fn finish(
        self,
        streamer: &mut QueryStreamer<'_>,
    ) -> StudioResult<Option<sqlly_core::ServerStatistics>> {
        let statistics = Some(self.statistics.unwrap_or_default());
        if self.cancelled_by_server {
            let detail = self.errors.join("\n");
            return Err(StudioError::QueryExecution(if detail.is_empty() {
                "the cluster cancelled the query".to_string()
            } else {
                format!("the cluster cancelled the query: {detail}")
            }));
        }
        if self.errors.is_empty() {
            return Ok(statistics);
        }
        if self.primary_tables == 0 {
            return Err(StudioError::QueryExecution(self.errors.join("\n")));
        }
        streamer.message(format!(
            "Partial results: the cluster reported an error after returning some rows, so the results above are incomplete.\n{}",
            self.errors.join("\n")
        ))?;
        Ok(statistics)
    }
}

async fn flush_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending::<()>().await,
    }
}

/// How one capability fared in the connection test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityState {
    Ok,
    Denied(String),
    Unsupported(String),
    Unknown(String),
}

impl CapabilityState {
    /// Stable code for the probe's result row (`ok`, `denied`,
    /// `unsupported`, `unknown`).
    pub fn code(&self) -> &'static str {
        match self {
            CapabilityState::Ok => "ok",
            CapabilityState::Denied(_) => "denied",
            CapabilityState::Unsupported(_) => "unsupported",
            CapabilityState::Unknown(_) => "unknown",
        }
    }

    pub fn detail(&self) -> Option<&str> {
        match self {
            CapabilityState::Ok => None,
            CapabilityState::Denied(d)
            | CapabilityState::Unsupported(d)
            | CapabilityState::Unknown(d) => Some(d.as_str()),
        }
    }

    fn from_error(error: &StudioError) -> CapabilityState {
        match error {
            StudioError::PermissionDenied(text) => CapabilityState::Denied(text.clone()),
            other => CapabilityState::Unknown(other.to_string()),
        }
    }
}

/// The connection test's capability checklist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityReport {
    pub query: CapabilityState,
    pub schema_discovery: CapabilityState,
    pub management_read: CapabilityState,
    pub statistics: CapabilityState,
}

impl CapabilityReport {
    /// `(capability code, state)` in display order. Codes: `query`,
    /// `schema_discovery`, `management_read`, `statistics`.
    pub fn rows(&self) -> [(&'static str, &CapabilityState); 4] {
        [
            ("query", &self.query),
            ("schema_discovery", &self.schema_discovery),
            ("management_read", &self.management_read),
            ("statistics", &self.statistics),
        ]
    }
}

/// Run the capability checklist: a trivial query (which also tells whether
/// the cluster reports statistics), the database's table list (schema
/// discovery) and the cluster's database list (management read). Only a
/// sign-in or network failure is an error; a denied management read is
/// reported, never fatal.
pub async fn probe_capabilities(client: &KustoClient) -> StudioResult<CapabilityReport> {
    let (query, statistics) = match collect_on_client(client, "print sqlly_probe = 1").await {
        Ok(collected) => (
            CapabilityState::Ok,
            match collected.statistics {
                Some(stats) if !stats.raw_json.is_empty() => CapabilityState::Ok,
                _ => CapabilityState::Unsupported(
                    "the cluster sent no resource consumption for the probe query".to_string(),
                ),
            },
        ),
        Err(error @ (StudioError::Authentication(_) | StudioError::Connection(_))) => {
            return Err(error);
        }
        Err(error) => (
            CapabilityState::from_error(&error),
            CapabilityState::Unknown("the probe query did not run".to_string()),
        ),
    };
    let schema_discovery = match collect_on_client(client, ".show tables | count").await {
        Ok(_) => CapabilityState::Ok,
        Err(error) => CapabilityState::from_error(&error),
    };
    let management_read = match collect_on_client(client, ".show databases | count").await {
        Ok(_) => CapabilityState::Ok,
        Err(error) => CapabilityState::from_error(&error),
    };
    Ok(CapabilityReport {
        query,
        schema_discovery,
        management_read,
        statistics,
    })
}

/// `SqlTransport` implementation for Kusto, usable with the shared
/// [`ConnectionService`].
/// Sign-in worked but the probe's database does not exist: say that in
/// plain words instead of the service's `BadRequest_EntityNotFound … kind
/// 'Database'` text. A blank Database field means the probe ran against
/// [`DEFAULT_DATABASE`], which the user never typed and most clusters lack.
pub(crate) fn database_missing_error(database: Option<&str>, text: &str) -> Option<StudioError> {
    if !(text.contains("EntityNotFound") && text.contains("'Database'")) {
        return None;
    }
    let message = match database.map(str::trim).filter(|d| !d.is_empty()) {
        None => sqlly_core::DisplayMessage::new(
            "services.errors.kusto_database_required",
            "Signed in to the cluster, but no database was entered. Kusto runs every query in a database: enter one in Database (for example Samples on help.kusto.windows.net).",
        ),
        Some(name) => sqlly_core::DisplayMessage::new(
            "services.errors.kusto_database_not_found",
            format!(
                "Signed in to the cluster, but it has no database named '{name}'. Check the name in Database; Kusto database names are case-sensitive."
            ),
        )
        .with_arg("database", name),
    };
    Some(StudioError::ConnectionMessage(message))
}

/// A pasted bearer token the cluster refused: almost always expired, since
/// Entra access tokens last about an hour. Say so, with the way out.
pub(crate) fn token_rejected_error(text: &str) -> StudioError {
    StudioError::ConnectionMessage(sqlly_core::DisplayMessage::new(
        "services.errors.kusto_token_rejected",
        format!(
            "The cluster refused the token ({text}). Pasted tokens expire about an hour after they are issued: paste a fresh one, or switch Authentication to Microsoft Entra so SQLLY signs in for you."
        ),
    )
    .with_arg("details", text))
}

#[derive(Debug, Clone, Default)]
pub struct KustoTransport;

#[async_trait::async_trait]
impl SqlTransport for KustoTransport {
    /// Succeeds when a query runs; the capability checklist (management
    /// reads, statistics) is the server-details probe's job and never fails
    /// the test.
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let client = open_client(profile).await?;
        let timeout = profile.timeout();
        match tokio::time::timeout(timeout, collect_on_client(&client, "print sqlly_probe = 1"))
            .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(StudioError::QueryExecution(text))) => {
                Err(database_missing_error(profile.database.as_deref(), &text)
                    .unwrap_or(StudioError::Connection(text)))
            }
            Ok(Err(StudioError::Authentication(text)))
                if matches!(profile.authentication, AuthenticationType::AuthToken { .. }) =>
            {
                Err(token_rejected_error(&text))
            }
            Ok(Err(other)) => Err(other),
            Err(_) => Err(StudioError::Connection(format!(
                "timed out connecting to {} after {timeout:?}",
                client.base_url()
            ))),
        }
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let client = open_client(profile).await?;
        let set = query_rows_on_client(
            &client,
            ".show databases | project DatabaseName | order by DatabaseName asc",
        )
        .await?;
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

/// A Kusto profile for a cluster URI, signing in with a static bearer
/// token (`None` for the local emulator). Used by the live tests and the
/// CLI.
pub fn profile_for(
    name: &str,
    cluster: &str,
    database: Option<&str>,
    token: Option<&str>,
) -> ConnectionProfile {
    let mut profile =
        ConnectionProfile::sql_login(name, cluster.trim(), "", SecretRef::empty_in_memory());
    profile.database_type = sqlly_core::DatabaseType::Kusto;
    profile.port = 443;
    profile.database = database
        .map(str::to_string)
        .filter(|d| !d.trim().is_empty());
    profile.encrypt = true;
    profile.timeout_seconds = profile.timeout_seconds.max(30);
    if let Some(token) = token.filter(|t| !t.trim().is_empty()) {
        profile.authentication = AuthenticationType::EntraBrowser;
        profile.runtime_entra_access_token = Some(token.trim().to_string());
    }
    profile
}

/// The live-test profile from `SQLLY_KUSTO_URL` (+ optional
/// `SQLLY_KUSTO_TOKEN`, `SQLLY_KUSTO_DB`), or `None` so tests self-skip.
pub fn live_profile_from_env(name: &str) -> Option<ConnectionProfile> {
    let url = std::env::var("SQLLY_KUSTO_URL")
        .ok()
        .filter(|u| !u.trim().is_empty())?;
    let token = std::env::var("SQLLY_KUSTO_TOKEN").ok();
    let database = std::env::var("SQLLY_KUSTO_DB").ok();
    if let Err(error) = KustoEndpoint::parse(&url) {
        eprintln!("SQLLY_KUSTO_URL is not usable: {error}");
        return None;
    }
    Some(profile_for(
        name,
        &url,
        database.as_deref(),
        token.as_deref(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_token_says_it_probably_expired() {
        let err = token_rejected_error("HTTP 401: Unauthorized");
        let StudioError::ConnectionMessage(message) = err else {
            panic!("expected a localized message");
        };
        assert_eq!(message.key(), Some("services.errors.kusto_token_rejected"));
        assert!(message.fallback().contains("expire"));
    }

    #[test]
    fn sqlly_directive_lines_become_kql_comments() {
        let text = "-- sqlly grid: lock\n  -- sqlly pivot: row:State\nStormEvents\n| where x == '-- sqlly'";
        assert_eq!(
            wire_text(text, "db"),
            "// sqlly grid: lock\n  // sqlly pivot: row:State\nStormEvents\n| where x == '-- sqlly'"
        );
        assert_eq!(wire_text("  T | take 1\n", "db"), "T | take 1");
    }

    // Regression: the read-only policy and the query/command routing read
    // the raw text while the body sent had its directive lines rewritten, so
    // a command under a directive line was judged a tabular read and sent to
    // the query endpoint. All three now read `wire_text`.
    #[test]
    fn a_command_under_a_directive_line_is_judged_and_routed_as_a_command() {
        for raw in [
            "-- sqlly grid: lock\n.drop table T",
            "-- SQLLY grid: lock\n.drop table T",
            "\u{feff}.drop table T",
            "\u{200b}.drop table T",
        ] {
            let text = wire_text(raw, "db");
            assert!(is_management_command(&text), "{raw:?} routes as a command");
            let mut profile = profile_for("t", "https://help.kusto.windows.net", None, None);
            profile.enforce_read_only = true;
            assert!(
                sqlly_intel::query::safety::apply_connection_policy_for(&profile, &text).is_err(),
                "{raw:?} is refused on a read-only connection"
            );
        }
    }

    #[test]
    fn the_environment_fallback_has_one_condition() {
        // `access_token` takes the environment exactly when `defers_to_env`
        // says so: a profile with its own credential never reads it.
        let endpoint = KustoEndpoint::parse("https://help.kusto.windows.net").unwrap();
        let mut profile = profile_for("t", "https://help.kusto.windows.net", None, Some("minted"));
        assert!(!defers_to_env(&profile));
        assert_eq!(
            access_token(&profile, &endpoint).unwrap().as_deref(),
            Some("minted")
        );
        profile.authentication = AuthenticationType::SqlLogin {
            username: "someone".into(),
            secret_ref: SecretRef::empty_in_memory(),
        };
        assert!(!defers_to_env(&profile));
        let StudioError::InvalidProfileMessage(message) =
            access_token(&profile, &endpoint).unwrap_err()
        else {
            panic!("expected a localized message");
        };
        assert_eq!(message.key(), Some("services.errors.kusto_entra_required"));
    }

    #[tokio::test]
    async fn clients_for_one_cluster_share_an_http_client() {
        let profile = profile_for("t", "http://localhost:18080", None, None);
        let endpoint = KustoEndpoint::parse(&profile.server).unwrap();
        http_client(&profile, &endpoint).unwrap();
        let key_count = || {
            http_clients()
                .lock()
                .keys()
                .filter(|k| k.base_url == "http://localhost:18080")
                .count()
        };
        assert_eq!(key_count(), 1);
        http_client(&profile, &endpoint).unwrap();
        assert_eq!(key_count(), 1, "the second open reuses the cached client");
        let mut slower = profile.clone();
        slower.timeout_seconds += 7;
        http_client(&slower, &endpoint).unwrap();
        assert_eq!(
            key_count(),
            2,
            "a different connect timeout is a different client"
        );
    }

    #[test]
    fn a_missing_database_is_explained_not_quoted() {
        let service =
            "BadRequest_EntityNotFound: Entity ID 'NetDefaultDB' of kind 'Database' was not found.";
        let blank = database_missing_error(None, service).unwrap().message();
        assert_eq!(blank.key(), Some("services.errors.kusto_database_required"));
        assert!(!blank.fallback().contains("NetDefaultDB"));
        let typo = database_missing_error(Some("samples"), service)
            .unwrap()
            .message();
        assert_eq!(typo.key(), Some("services.errors.kusto_database_not_found"));
        assert!(typo.fallback().contains("'samples'"));
        // Other failures keep the service's own text.
        assert!(database_missing_error(None, "Unauthorized (401)").is_none());
        assert!(
            database_missing_error(None, "EntityNotFound: Entity ID 'T' of kind 'Table'").is_none()
        );
    }

    #[test]
    fn timespans_format_for_server_timeout() {
        assert_eq!(format_timespan(Duration::from_secs(90)), "00:01:30");
        assert_eq!(
            format_timespan(Duration::from_secs(3 * 3600 + 5)),
            "03:00:05"
        );
        assert_eq!(
            format_timespan(Duration::from_secs(86_400 + 60)),
            "1.00:01:00"
        );
    }

    #[test]
    fn placeholder_becomes_the_bracketed_database() {
        let text = format!(".show database {KUSTO_CURRENT_DATABASE_PLACEHOLDER} schema");
        assert_eq!(
            resolve_placeholder(&text, "Sam'ples"),
            r".show database ['Sam\'ples'] schema"
        );
    }

    #[test]
    fn tokens_go_only_to_kusto_hosts() {
        let mut profile = profile_for("t", "https://help.kusto.windows.net", None, Some("tok"));
        let endpoint = KustoEndpoint::parse(&profile.server).unwrap();
        assert_eq!(
            access_token(&profile, &endpoint).unwrap().as_deref(),
            Some("tok")
        );

        profile.server = "https://evil.example.com".into();
        assert!(KustoEndpoint::parse(&profile.server).is_err());

        let local = profile_for("t", "http://localhost:8080", None, Some("tok"));
        let endpoint = KustoEndpoint::parse(&local.server).unwrap();
        assert_eq!(access_token(&local, &endpoint).unwrap(), None);
    }

    #[test]
    fn requests_carry_identity_headers_and_bearer_only_for_kusto() {
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(
                crate::pg::rustls_config(
                    &profile_for("t", "https://help.kusto.windows.net", None, None),
                    sqlly_core::TlsMode::VerifyFull,
                )
                .unwrap(),
            )
            .build()
            .unwrap();
        let endpoint = KustoEndpoint::parse("https://help.kusto.windows.net").unwrap();
        let request = send_builder(
            &http,
            &endpoint,
            Some("tok"),
            "/v2/rest/query",
            "SQLLY.Query;1",
            json!({}),
        )
        .build()
        .unwrap();
        assert_eq!(
            request.url().as_str(),
            "https://help.kusto.windows.net/v2/rest/query"
        );
        let headers = request.headers();
        assert_eq!(headers["x-ms-client-request-id"], "SQLLY.Query;1");
        assert_eq!(headers["x-ms-app"], "SQLLY");
        assert_eq!(headers["authorization"], "Bearer tok");

        let local = KustoEndpoint::parse("http://localhost:8080").unwrap();
        let request = send_builder(&http, &local, Some("tok"), "/v1/rest/mgmt", "id", json!({}))
            .build()
            .unwrap();
        assert!(request.headers().get("authorization").is_none());
    }

    // Regression (KC-22): an empty Auth token passed Test Connection on a
    // token from the environment and nothing said so. The fallback is now
    // named so the UI can tell the user; a profile with its own credential
    // never reports one.
    #[test]
    fn token_env_fallback_names_the_variable_that_signs_in() {
        let host = "help.kusto.windows.net";
        let scoped = token_env_variables(host)[0].clone();
        assert_eq!(scoped, "SQLLY_ENTRA_TOKEN_HELP_KUSTO_WINDOWS_NET");
        let only = |set: &'static str| move |name: &str| (name == set).then(|| "tok".to_string());

        let mut profile = profile_for("t", "https://help.kusto.windows.net", None, None);
        profile.authentication = AuthenticationType::AuthToken {
            secret_ref: SecretRef::empty_in_memory(),
        };
        assert_eq!(
            token_env_fallback_from(&profile, only("SQLLY_KUSTO_TOKEN")),
            Some("SQLLY_KUSTO_TOKEN".to_string())
        );
        // The host-scoped variable wins over the generic ones.
        assert_eq!(
            token_env_fallback_from(&profile, |_: &str| Some("tok".to_string())),
            Some(scoped.clone())
        );
        // Nothing set, or only a blank value: no fallback to report.
        assert_eq!(token_env_fallback_from(&profile, |_: &str| None), None);
        assert_eq!(
            token_env_fallback_from(&profile, |_: &str| Some("  ".to_string())),
            None
        );

        // An Entra sign-in with a minted token uses it, not the environment.
        profile.authentication = AuthenticationType::EntraBrowser;
        profile.runtime_entra_access_token = Some("minted".into());
        assert_eq!(
            token_env_fallback_from(&profile, only("SQLLY_KUSTO_TOKEN")),
            None
        );
        profile.runtime_entra_access_token = None;
        assert_eq!(
            token_env_fallback_from(&profile, only("SQLLY_ENTRA_ACCESS_TOKEN")),
            Some("SQLLY_ENTRA_ACCESS_TOKEN".to_string())
        );

        // A pasted token is the profile's own: never attributed to the
        // environment.
        profile.authentication = AuthenticationType::AuthToken {
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "pasted".into(),
            },
        };
        assert_eq!(
            token_env_fallback_from(&profile, only("SQLLY_KUSTO_TOKEN")),
            None
        );
    }

    #[tokio::test]
    async fn open_client_refuses_untrusted_hosts_and_missing_sign_in() {
        let mut profile = profile_for("t", "https://evil.example.com", None, Some("tok"));
        assert!(matches!(
            open_client(&profile).await,
            Err(StudioError::InvalidProfile(_))
        ));
        profile.server = "https://help.kusto.windows.net".into();
        profile.authentication = AuthenticationType::EntraBrowser;
        profile.runtime_entra_access_token = None;
        // The environment fallback may hold a token on a developer machine;
        // assert only when it does not.
        if std::env::var("SQLLY_ENTRA_ACCESS_TOKEN").is_err()
            && std::env::var("SQLLY_KUSTO_TOKEN").is_err()
            && std::env::var("SQLLY_ENTRA_TOKEN_HELP_KUSTO_WINDOWS_NET").is_err()
        {
            let Err(StudioError::AuthenticationMessage(message)) = open_client(&profile).await
            else {
                panic!("expected the localized no-sign-in error");
            };
            assert_eq!(
                message.key(),
                Some("services.errors.kusto_no_entra_sign_in")
            );
        }
    }

    #[test]
    fn cancel_outcomes_say_who_stopped_the_query() {
        let confirmed = CancelOutcome::ServerConfirmed {
            request_id: "SQLLY.Query;1".into(),
        }
        .message()
        .unwrap();
        assert!(confirmed.contains("cluster confirmed"));
        let client_only = CancelOutcome::ClientOnly {
            request_id: "SQLLY.Query;1".into(),
            reason: "HTTP 403".into(),
        }
        .message()
        .unwrap();
        assert!(client_only.contains("did not confirm"));
        assert!(CancelOutcome::Idle.message().is_none());
    }
}

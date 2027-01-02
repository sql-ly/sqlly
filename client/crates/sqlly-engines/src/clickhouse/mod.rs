//! # ClickHouse driver
//!
//! ClickHouse over its HTTP interface (port 8123, or 8443 with TLS),
//! mirroring the other drivers' shape: [`open_client`] /
//! [`execute_on_client`] for the streaming query path,
//! [`query_rows_on_client`] / [`execute_batch_on_client`] for small
//! materialized reads and raw batches, and [`ClickHouseTransport`]
//! implementing `crate::driver::SqlTransport` for the lifecycle service.
//!
//! Every statement is one `POST /` with the SQL as the body and the query
//! parameters in the URL: a fresh `query_id` (published immediately in
//! [`sqlly_core::ServerStatistics`] so the UI can copy or cancel it), one
//! `session_id` per client (so `USE`, `SET` and temporary tables carry
//! across the statements of a script), the profile's database, and
//! `JSONCompactEachRowWithNamesAndTypes` as the default output format.
//! While each statement streams, a per-statement watcher samples
//! `system.processes` (`log_queries=0`, `/* sqlly:health */`) and merges
//! monotonic high-water marks with the closing `X-ClickHouse-Progress` and
//! `X-ClickHouse-Summary` headers.

#![forbid(unsafe_code)]

pub mod capability;
pub mod format;
pub mod named;
pub mod progress;

pub use capability::{
    CAPABILITIES_SCHEMA_VERSION, ClickHouseCapabilities, CloudDisposition, ProbeSettings,
    ServerVersion, probe_capabilities,
};
pub use named::{
    NAMED_PARAMS_PREFIX, NamedParam, NamedParamValue, decode_named_params_envelope,
    encode_named_param, encode_named_params_envelope, named_placeholders, validate_named_values,
};
pub use progress::{
    PROGRESS_POLL_INTERVAL, PROGRESS_POLL_MAX_INTERVAL, QueryProgress, QueryProgressReceiver,
    QueryProgressSender, progress_channel,
};

use std::borrow::Cow;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sqlly_core::{
    AuthenticationType, CellValue, ConnectionProfile, DatabaseSummary, EventBus,
    MaterializedResultSet, ResultColumn, RowSender, SecretProvider, SecretRef, ServerStatistics,
    SqlParam, StudioError, StudioResult, TlsMode,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::driver::QueryStreamer;
pub use crate::driver::{ConnectionService, SqlTransport};
use format::{
    Line, RESULT_FORMAT, ResponseParser, error_message, is_authentication_error,
    is_query_statement, split_script, written_rows_from_summary,
};
use progress::{
    MAX_CONCURRENT_WATCHERS, ProgressProbe, StatementProgressTracker, StatementWatcher,
};

/// The default plaintext HTTP port.
pub const DEFAULT_PORT: u16 = 8123;

/// The conventional HTTPS port for ClickHouse and ClickHouse Cloud.
pub const DEFAULT_TLS_PORT: u16 = 8443;

/// Grace added on top of `profile.statement_timeout()` for reqwest's
/// per-request timeout so ClickHouse's own `max_execution_time` exception
/// reaches the client before the socket is dropped locally.
const STATEMENT_TIMEOUT_GRACE: Duration = Duration::from_secs(5);

/// Timeout for each server-side `KILL QUERY` HTTP request.
const CANCEL_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

/// Bounded line batch for statements with an explicit non-JSON `FORMAT`
/// (`FORMAT CSV`, `FORMAT Pretty`, `EXPLAIN`, …), avoiding unbounded buffering.
const TEXT_STREAM_BATCH_LINES: usize = 512;

/// A live ClickHouse "connection": an HTTP client plus the session it
/// speaks in. Nothing is held open between statements, so dropping the
/// client costs nothing; the server forgets the session after its timeout.
pub struct ClickHouseClient {
    http: reqwest::Client,
    base_url: String,
    server_host: String,
    user: String,
    password: String,
    database: Option<String>,
    session_id: String,
    statement_timeout: Option<Duration>,
    /// True once the server rejected URL setting overrides with `Code: 164`
    /// (`READONLY` mode, `readonly = 1`). Protocol parameters (`query_id`,
    /// `session_id`, `default_format`, `database`, `wait_end_of_query`, and
    /// `param_*`) still work under `readonly = 1`.
    readonly_mode: AtomicBool,
    progress_permits: Arc<Semaphore>,
    /// The `query_id` of the statement currently streaming, for Cancel.
    running: Arc<parking_lot::Mutex<Option<String>>>,
    cancel: Arc<parking_lot::Mutex<CancellationToken>>,
}

impl ClickHouseClient {
    /// The base URL requests are sent to (`http://host:8123/` or `https://host:8443/`).
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn server_host(&self) -> &str {
        &self.server_host
    }

    /// Build a POST request with protocol parameters, optional setting
    /// parameters (skipped when the account is `readonly = 1`), and
    /// `param_<name>` query parameters.
    fn request_with(
        &self,
        query_id: &str,
        wait_end_of_query: bool,
        statement_timeout: Option<Duration>,
        params: &[(String, String)],
    ) -> reqwest::RequestBuilder {
        let readonly = self.readonly_mode.load(Ordering::Relaxed);
        let mut request = self
            .http
            .post(&self.base_url)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.password)
            .query(&[
                ("query_id", query_id),
                ("session_id", self.session_id.as_str()),
                ("default_format", RESULT_FORMAT),
            ]);
        if !readonly {
            // Wide integers, decimals and NaN/Inf arrive quoted so they
            // survive JSON intact; `format` turns them back into cells.
            request = request.query(&[
                ("output_format_json_quote_64bit_integers", "1"),
                ("output_format_json_quote_denormals", "1"),
                ("output_format_json_quote_decimals", "1"),
            ]);
        }
        if let Some(database) = &self.database {
            request = request.query(&[("database", database.as_str())]);
        }
        if wait_end_of_query {
            request = request.query(&[("wait_end_of_query", "1")]);
        }
        if let Some(limit) = statement_timeout.filter(|d| !d.is_zero()) {
            if !readonly {
                let secs = limit.as_secs().max(1).to_string();
                request = request.query(&[("max_execution_time", secs.as_str())]);
            }
            request = request.timeout(limit + STATEMENT_TIMEOUT_GRACE);
        }
        if !params.is_empty() {
            request = request.query(params);
        }
        request
    }

    /// Standalone target for the `system.processes` watcher (no `session_id`
    /// and no `database` parameter).
    fn probe(&self) -> ProgressProbe {
        ProgressProbe::new(
            self.http.clone(),
            self.base_url.clone(),
            self.user.clone(),
            self.password.clone(),
        )
    }

    /// Internal probe helper for [`capability::probe_capabilities`]: sends
    /// `log_queries=0` when allowed so capability checks stay out of
    /// `system.query_log`, falling back cleanly on `readonly = 1` roles.
    pub(crate) async fn query_probe_rows(&self, sql: &str) -> StudioResult<MaterializedResultSet> {
        let extra = if self.readonly_mode.load(Ordering::Relaxed) {
            Vec::new()
        } else {
            vec![("log_queries".to_string(), "0".to_string())]
        };
        let fetched = fetch_with_params(self, sql.trim(), false, &extra).await?;
        Ok(MaterializedResultSet {
            columns: fetched.columns.unwrap_or_default(),
            rows: fetched.rows,
        })
    }
}

/// Server-side cancellation handle for a [`ClickHouseClient`]: stops the
/// driver's response loop and asks the server to kill the running statement
/// scoped to `currentUser()`.
#[derive(Clone)]
pub struct ClickHouseCancelHandle {
    http: reqwest::Client,
    base_url: String,
    user: String,
    password: String,
    running: Arc<parking_lot::Mutex<Option<String>>>,
    cancel: Arc<parking_lot::Mutex<CancellationToken>>,
}

pub(crate) fn kill_query_sql(query_id: &str, sync: bool) -> String {
    let escaped = query_id.replace('\\', "\\\\").replace('\'', "\\'");
    let mode = if sync { "SYNC" } else { "ASYNC" };
    format!("KILL QUERY WHERE query_id = '{escaped}' AND user = currentUser() {mode} FORMAT Null")
}

impl ClickHouseCancelHandle {
    /// Cancel: the running statement's id is captured and the driver loop
    /// released synchronously; the returned future sends a scoped
    /// `KILL QUERY … SYNC FORMAT Null` with a 3 s timeout, falling back to
    /// `ASYNC` only when `SYNC` times out or is rejected.
    pub fn cancel(self) -> impl std::future::Future<Output = StudioResult<()>> + Send + 'static {
        let query_id = self.running.lock().clone();
        self.cancel.lock().cancel();
        async move {
            let Some(query_id) = query_id else {
                return Ok(());
            };
            let sync_sql = kill_query_sql(&query_id, true);
            match send_kill_request(
                &self.http,
                &self.base_url,
                &self.user,
                &self.password,
                sync_sql,
            )
            .await
            {
                Ok(()) => Ok(()),
                Err(_) => {
                    let async_sql = kill_query_sql(&query_id, false);
                    send_kill_request(
                        &self.http,
                        &self.base_url,
                        &self.user,
                        &self.password,
                        async_sql,
                    )
                    .await
                }
            }
        }
    }
}

async fn send_kill_request(
    http: &reqwest::Client,
    base_url: &str,
    user: &str,
    password: &str,
    sql: String,
) -> StudioResult<()> {
    let response = http
        .post(base_url)
        .header("X-ClickHouse-User", user)
        .header("X-ClickHouse-Key", password)
        .timeout(CANCEL_REQUEST_TIMEOUT)
        .body(sql)
        .send()
        .await
        .map_err(|e| {
            let clean = e.without_url();
            StudioError::QueryExecution(format!("cancel request failed: {clean}"))
        })?;
    let status = response.status().as_u16();
    if status != 200 {
        let body = response.text().await.unwrap_or_default();
        return Err(StudioError::QueryExecution(format!(
            "cancel request failed: {}",
            error_message(status, &body)
        )));
    }
    Ok(())
}

/// Obtain a cancellation handle for the client.
pub fn cancel_handle(client: &ClickHouseClient) -> ClickHouseCancelHandle {
    ClickHouseCancelHandle {
        http: client.http.clone(),
        base_url: client.base_url.clone(),
        user: client.user.clone(),
        password: client.password.clone(),
        running: Arc::clone(&client.running),
        cancel: Arc::clone(&client.cancel),
    }
}

/// The login the driver sends. Only SQL logins apply; ClickHouse's `default`
/// user is assumed when the username is blank.
fn credentials(profile: &ConnectionProfile) -> StudioResult<(String, String)> {
    match &profile.authentication {
        AuthenticationType::SqlLogin {
            username,
            secret_ref,
        } => {
            let user = if username.trim().is_empty() {
                "default".to_string()
            } else {
                username.trim().to_string()
            };
            let password =
                if secret_ref.key.is_empty() && secret_ref.provider == SecretProvider::InMemory {
                    String::new()
                } else {
                    secret_ref.resolve()?
                };
            Ok((user, password))
        }
        AuthenticationType::Integrated => Err(StudioError::NotImplemented(
            "Integrated authentication is not supported for ClickHouse connections",
        )),
        AuthenticationType::EntraDeviceCode | AuthenticationType::EntraBrowser => {
            Err(StudioError::InvalidProfile(
                "Microsoft Entra authentication applies to SQL Server, not ClickHouse".into(),
            ))
        }
        AuthenticationType::AwsRdsIam { .. } | AuthenticationType::GcpCloudSqlIam { .. } => {
            Err(StudioError::InvalidProfile(
                "Cloud IAM sign-in is not available for ClickHouse connections".into(),
            ))
        }
        AuthenticationType::AuthToken { .. } => Err(StudioError::InvalidProfile(
            "Auth-token sign-in applies to libSQL / Turso, not ClickHouse".into(),
        )),
        AuthenticationType::Warehouse(_) => Err(StudioError::InvalidProfile(
            "Cloud warehouse sign-in is not available for ClickHouse connections".into(),
        )),
        AuthenticationType::PostgresOAuth { .. } => Err(StudioError::InvalidProfile(
            "PostgreSQL OAuth sign-in applies to PostgreSQL, not ClickHouse".into(),
        )),
    }
}

/// The URL the driver will POST to for a profile: `http` when the profile's
/// TLS mode is `Disable`, `https` otherwise. IPv6 hosts are bracketed.
pub fn base_url_for(profile: &ConnectionProfile, host: &str, port: u16) -> String {
    let tls = profile.effective_tls_mode() != TlsMode::Disable;
    let scheme = if tls { "https" } else { "http" };
    let host = host.trim();
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let port = if port == 0 {
        if tls { DEFAULT_TLS_PORT } else { DEFAULT_PORT }
    } else {
        port
    };
    format!("{scheme}://{host}:{port}/")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointTarget {
    base_url: String,
    dns_override: Option<(String, SocketAddr)>,
    no_proxy: bool,
}

fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok()
}

/// Determine the URL and DNS override for `profile` given the `(dialed_host,
/// dialed_port)` returned by [`crate::ssh::TunnelManager::endpoint_for`].
///
/// When connecting over `https` through an SSH/proxy tunnel (`dialed_host` is
/// `127.0.0.1` while `server_name_behind_tunnel` is a remote hostname like
/// `abc.clickhouse.cloud`), reqwest is configured with `.no_proxy()` and
/// `.resolve(remote_host, local_socket_addr)` and dials
/// `https://<remote_host>:<local_port>/` so rustls sends the real SNI and
/// `VerifyFull` validates the certificate against the real ClickHouse host.
fn endpoint_target_for(
    profile: &ConnectionProfile,
    dialed_host: &str,
    dialed_port: u16,
) -> EndpointTarget {
    let tls = profile.effective_tls_mode() != TlsMode::Disable;
    let effective_port = if dialed_port == 0 {
        if tls { DEFAULT_TLS_PORT } else { DEFAULT_PORT }
    } else {
        dialed_port
    };
    let dialed_ip = parse_ip_literal(dialed_host);
    let is_loopback = dialed_ip.is_some_and(|ip| ip.is_loopback())
        || dialed_host.trim().eq_ignore_ascii_case("localhost");

    if tls
        && let Some(remote_host) = crate::ssh::server_name_behind_tunnel(profile, dialed_host)
        && let Some(local_ip) = dialed_ip
        && parse_ip_literal(remote_host).is_none()
    {
        let local_addr = SocketAddr::new(local_ip, effective_port);
        return EndpointTarget {
            base_url: base_url_for(profile, remote_host, effective_port),
            dns_override: Some((remote_host.to_string(), local_addr)),
            no_proxy: true,
        };
    }

    EndpointTarget {
        base_url: base_url_for(profile, dialed_host, effective_port),
        dns_override: None,
        no_proxy: is_loopback,
    }
}

/// Open a client for the profile and verify it with `SELECT version()`.
/// Fails closed like the socket drivers: an encrypted profile whose
/// certificate does not validate errors instead of downgrading.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<ClickHouseClient> {
    let ready = sqlly_core::external_secret::ready(profile).await?;
    let profile = ready.as_ref();
    let (host, port) = crate::ssh::TunnelManager::global()
        .endpoint_for(profile)
        .await?;
    let (user, password) = credentials(profile)?;
    let mode = profile.effective_tls_mode();
    let tls_mode = match mode {
        TlsMode::Disable | TlsMode::Legacy => TlsMode::VerifyFull,
        explicit => explicit,
    };
    let tls = crate::pg::rustls_config(profile, tls_mode)?;
    let target = endpoint_target_for(profile, &host, port);
    let mut builder = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(profile.timeout());
    if target.no_proxy {
        builder = builder.no_proxy();
    }
    if let Some((ref domain, addr)) = target.dns_override {
        builder = builder.resolve(domain, addr);
    }
    let http = builder
        .build()
        .map_err(|e| StudioError::Connection(format!("cannot build the HTTP client: {e}")))?;
    let server_host = profile.server.trim();
    let client = ClickHouseClient {
        http,
        base_url: target.base_url,
        server_host: if server_host.is_empty() {
            host.trim().to_string()
        } else {
            server_host.to_string()
        },
        user,
        password,
        database: profile
            .database
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        session_id: uuid::Uuid::new_v4().to_string(),
        statement_timeout: profile.statement_timeout(),
        readonly_mode: AtomicBool::new(false),
        progress_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_WATCHERS)),
        running: Arc::new(parking_lot::Mutex::new(None)),
        cancel: Arc::new(parking_lot::Mutex::new(CancellationToken::new())),
    };
    let timeout = profile.timeout();
    let probe = tokio::time::timeout(timeout, fetch(&client, "SELECT version()", false))
        .await
        .map_err(|_| {
            StudioError::Connection(format!(
                "timed out connecting to {} after {:?}",
                redact_url_for_error(&client.base_url),
                timeout
            ))
        })?;
    match probe {
        Ok(_) => {}
        Err(StudioError::QueryExecution(text)) => {
            return Err(StudioError::Connection(text));
        }
        Err(other) => return Err(other),
    }
    apply_startup_sql(&client, profile).await?;
    Ok(client)
}

async fn apply_startup_sql(
    client: &ClickHouseClient,
    profile: &ConnectionProfile,
) -> StudioResult<()> {
    let Some(batches) = sqlly_core::startup_sql_batches(profile) else {
        return Ok(());
    };
    for batch in batches {
        execute_batch_on_client(client, batch)
            .await
            .map_err(sqlly_core::startup_sql_failed)?;
    }
    Ok(())
}

/// Strip query parameters and userinfo credentials from any URL before it
/// enters an error string.
fn redact_url_for_error(raw: &str) -> String {
    let without_query = match raw.find('?') {
        Some(q) => &raw[..q],
        None => raw,
    };
    let Some(scheme_end) = without_query.find("://") else {
        return without_query.to_string();
    };
    let (head, rest) = without_query.split_at(scheme_end + 3);
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let path = &rest[authority_end..];
    match authority.rfind('@') {
        Some(at) => format!("{head}{}{path}", &authority[at + 1..]),
        None => without_query.to_string(),
    }
}

fn transport_error(client: &ClickHouseClient, error: reqwest::Error) -> StudioError {
    let is_timeout = error.is_timeout();
    let is_connect = error.is_connect();
    let is_request = error.is_request();
    let clean = error.without_url();
    let target = redact_url_for_error(&client.base_url);
    if is_timeout {
        if is_connect {
            return StudioError::Connection(format!("timed out connecting to {target}: {clean}"));
        }
        return StudioError::QueryExecution(format!("statement timed out on {target}: {clean}"));
    }
    if is_connect || is_request {
        return StudioError::Connection(format!("cannot reach {target}: {clean}"));
    }
    StudioError::QueryExecution(format!("ClickHouse response ended early: {clean}"))
}

fn is_readonly_setting_rejection(status: u16, body: &str) -> bool {
    status != 200
        && (body.contains("Code: 164") || body.contains("(READONLY)"))
        && (body.contains("output_format_json_quote_")
            || body.contains("send_progress_in_http_headers")
            || body.contains("max_execution_time")
            || body.contains("log_queries"))
}

fn response_error(status: u16, body: &str) -> StudioError {
    let text = error_message(status, body);
    if is_authentication_error(status, body) {
        StudioError::Authentication(text)
    } else {
        StudioError::QueryExecution(text)
    }
}

/// A fully read statement response.
#[derive(Debug, Default)]
struct Fetched {
    columns: Option<Vec<ResultColumn>>,
    rows: Vec<Vec<CellValue>>,
    text: Vec<String>,
    written_rows: u64,
}

/// Run one statement and read its whole response (small reads: catalog
/// probes, `list_databases`, raw batches).
async fn fetch(
    client: &ClickHouseClient,
    text: &str,
    wait_end_of_query: bool,
) -> StudioResult<Fetched> {
    fetch_with_params(client, text, wait_end_of_query, &[]).await
}

/// [`fetch`] with URL query parameters appended.
async fn fetch_with_params(
    client: &ClickHouseClient,
    text: &str,
    wait_end_of_query: bool,
    params: &[(String, String)],
) -> StudioResult<Fetched> {
    let (status, summary, body) =
        send_and_read_whole(client, text, wait_end_of_query, params).await?;
    if status != 200 {
        return Err(response_error(status, &String::from_utf8_lossy(&body)));
    }
    let mut parser = ResponseParser::new();
    let mut fetched = Fetched {
        written_rows: summary
            .as_deref()
            .and_then(written_rows_from_summary)
            .unwrap_or(0),
        ..Fetched::default()
    };
    let mut lines = parser.push_bytes(&body);
    lines.extend(parser.finish());
    for line in lines {
        match line {
            Line::Header(columns) => fetched.columns = Some(columns),
            Line::Row(cells) => fetched.rows.push(cells),
            Line::ServerError(message) => return Err(StudioError::QueryExecution(message)),
            Line::Text(text) => fetched.text.push(text),
        }
    }
    Ok(fetched)
}

async fn send_and_read_whole(
    client: &ClickHouseClient,
    text: &str,
    wait_end_of_query: bool,
    params: &[(String, String)],
) -> StudioResult<(u16, Option<String>, bytes::Bytes)> {
    let query_id = uuid::Uuid::new_v4().to_string();
    let response = client
        .request_with(
            &query_id,
            wait_end_of_query,
            client.statement_timeout,
            params,
        )
        .body(text.to_string())
        .send()
        .await
        .map_err(|e| transport_error(client, e))?;
    let status = response.status().as_u16();
    let summary = summary_header(&response);
    let body = response
        .bytes()
        .await
        .map_err(|e| transport_error(client, e))?;
    if !client.readonly_mode.load(Ordering::Relaxed)
        && is_readonly_setting_rejection(status, &String::from_utf8_lossy(&body))
    {
        client.readonly_mode.store(true, Ordering::Relaxed);
        let filtered: Vec<(String, String)> = params
            .iter()
            .filter(|(k, _)| k.starts_with("param_"))
            .cloned()
            .collect();
        let retry_id = uuid::Uuid::new_v4().to_string();
        let retry_resp = client
            .request_with(
                &retry_id,
                wait_end_of_query,
                client.statement_timeout,
                &filtered,
            )
            .body(text.to_string())
            .send()
            .await
            .map_err(|e| transport_error(client, e))?;
        let retry_status = retry_resp.status().as_u16();
        let retry_summary = summary_header(&retry_resp);
        let retry_body = retry_resp
            .bytes()
            .await
            .map_err(|e| transport_error(client, e))?;
        return Ok((retry_status, retry_summary, retry_body));
    }
    Ok((status, summary, body))
}

fn summary_header(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get("X-ClickHouse-Summary")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// Materialized read of one statement, no safety policy. Statements that
/// return no rows yield an empty result set.
pub async fn query_rows_on_client(
    client: &ClickHouseClient,
    sql: &str,
) -> StudioResult<MaterializedResultSet> {
    let (envelope_params, clean_sql) = decode_named_params_envelope(sql)?;
    if !envelope_params.is_empty() {
        return query_rows_named_on_client(client, clean_sql, &envelope_params).await;
    }
    let fetched = fetch(client, clean_sql.trim(), !is_query_statement(clean_sql)).await?;
    Ok(MaterializedResultSet {
        columns: fetched.columns.unwrap_or_default(),
        rows: fetched.rows,
    })
}

/// [`query_rows_on_client`] with `{name:Type}` placeholders bound to
/// `named`: the values ride as `param_<name>` URL data, and the SQL text is
/// left untouched.
pub async fn query_rows_named_on_client(
    client: &ClickHouseClient,
    sql: &str,
    named: &[NamedParamValue],
) -> StudioResult<MaterializedResultSet> {
    let sql = sql.trim();
    validate_named_values(sql, named)?;
    let params = named::named_url_params(sql, named)?;
    let fetched = fetch_with_params(client, sql, !is_query_statement(sql), &params).await?;
    Ok(MaterializedResultSet {
        columns: fetched.columns.unwrap_or_default(),
        rows: fetched.rows,
    })
}

/// The first cell of the first row, as text, or `None` when the statement
/// returned nothing.
pub async fn query_scalar_on_client(
    client: &ClickHouseClient,
    sql: &str,
) -> StudioResult<Option<String>> {
    let set = query_rows_on_client(client, sql).await?;
    Ok(set
        .rows
        .first()
        .and_then(|row| row.first())
        .map(|cell| match cell {
            CellValue::String(s) => s.clone(),
            CellValue::I64(n) => n.to_string(),
            CellValue::F64(f) => f.to_string(),
            CellValue::Bool(b) => b.to_string(),
            CellValue::Null => String::new(),
            CellValue::Bytes(b) => format!("{} bytes", b.len()),
        }))
}

/// Run a raw script statement by statement with no safety policy and no
/// result decoding; the first failing statement ends the batch.
pub async fn execute_batch_on_client(client: &ClickHouseClient, sql: &str) -> StudioResult<()> {
    for statement in split_script(sql) {
        fetch(client, &statement, !is_query_statement(&statement)).await?;
    }
    Ok(())
}

/// Run a statement, returning the written-row count from the summary
/// header (INSERT / ALTER … UPDATE / DELETE); 0 for DDL.
pub async fn execute_statement_on_client(
    client: &ClickHouseClient,
    sql: &str,
) -> StudioResult<u64> {
    let (envelope_params, clean_sql) = decode_named_params_envelope(sql)?;
    if !envelope_params.is_empty() {
        return execute_named_on_client(client, clean_sql, &envelope_params).await;
    }
    let fetched = fetch(client, clean_sql.trim(), true).await?;
    Ok(fetched.written_rows)
}

/// Run one statement whose `?` placeholders (outside quotes, heredocs, and
/// comments) are bound to `params`, returning the written-row count.
pub async fn execute_params_on_client(
    client: &ClickHouseClient,
    sql: &str,
    params: &[SqlParam],
) -> StudioResult<u64> {
    let bound = bind_params(sql, params)?;
    execute_statement_on_client(client, &bound).await
}

/// Run one statement with `{name:Type}` placeholders bound to `named`,
/// returning the written-row count.
pub async fn execute_named_on_client(
    client: &ClickHouseClient,
    sql: &str,
    named: &[NamedParamValue],
) -> StudioResult<u64> {
    let sql = sql.trim();
    validate_named_values(sql, named)?;
    let params = named::named_url_params(sql, named)?;
    let fetched = fetch_with_params(client, sql, true, &params).await?;
    Ok(fetched.written_rows)
}

/// Splice `params` into the `?` placeholders of `sql`, skipping `?` inside
/// single-quoted strings, double-quoted and backtick-quoted identifiers,
/// `$tag$…$tag$` heredocs, `--` and `# ` / `#!` line comments, and nested
/// `/* … */` block comments.
pub fn bind_params(sql: &str, params: &[SqlParam]) -> StudioResult<String> {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + params.len() * 8);
    let mut next = params.iter();
    let mut pos = 0usize;
    let mut in_word = false;

    while pos < bytes.len() {
        if let Some(next_pos) = named::skip_clickhouse_non_code(bytes, pos, in_word) {
            out.push_str(&sql[pos..next_pos]);
            pos = next_pos;
            in_word = false;
            continue;
        }
        let b = bytes[pos];
        if b == b'?' {
            match next.next() {
                Some(param) => out.push_str(&param_literal(param)),
                None => {
                    return Err(StudioError::QueryExecution(
                        "more '?' placeholders than parameters".into(),
                    ));
                }
            }
            in_word = false;
            pos += 1;
            continue;
        }
        let ch = sql[pos..].chars().next().expect("pos < sql.len()");
        out.push(ch);
        in_word = named::is_word_byte(b);
        pos += ch.len_utf8();
    }

    if next.next().is_some() {
        return Err(StudioError::QueryExecution(
            "more parameters than '?' placeholders".into(),
        ));
    }
    Ok(out)
}

/// One parameter as a ClickHouse literal.
pub fn param_literal(param: &SqlParam) -> String {
    match param {
        SqlParam::Null => "NULL".to_string(),
        SqlParam::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        SqlParam::I64(n) => n.to_string(),
        SqlParam::F64(f) => {
            if f.is_nan() {
                "nan".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 { "inf" } else { "-inf" }.to_string()
            } else {
                format!("{f:?}")
            }
        }
        SqlParam::String(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        SqlParam::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|b| format!("{b:02X}")).collect();
            format!("unhex('{hex}')")
        }
    }
}

struct RunningQueryGuard<'a> {
    running: &'a parking_lot::Mutex<Option<String>>,
}

impl Drop for RunningQueryGuard<'_> {
    fn drop(&mut self) {
        *self.running.lock() = None;
    }
}

/// Run a script on an open client, streaming results and live
/// [`ServerStatistics`] through the shared driver contract. Supports
/// leading `/* sqlly:ch_params <json> */` envelopes transparently.
pub async fn execute_on_client(
    client: &ClickHouseClient,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    execute_on_client_with(client, profile, sql, events, rows_tx, &[], None).await
}

/// [`execute_on_client`] with live [`QueryProgress`] snapshots also
/// published to `progress` while each statement streams.
pub async fn execute_on_client_with_progress(
    client: &ClickHouseClient,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
    progress: &QueryProgressSender,
) -> StudioResult<()> {
    execute_on_client_with(client, profile, sql, events, rows_tx, &[], Some(progress)).await
}

/// The full streaming execute path: supports both explicit `named`
/// parameters and `/* sqlly:ch_params <json> */` envelopes, resets any
/// prior cancellation state on `client` so cancelled clients remain
/// reusable, and emits per-statement `query_id` + live/final
/// [`ServerStatistics`].
pub async fn execute_on_client_with(
    client: &ClickHouseClient,
    profile: &ConnectionProfile,
    sql: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
    named: &[NamedParamValue],
    progress: Option<&QueryProgressSender>,
) -> StudioResult<()> {
    // Reset a previously cancelled token so a cancelled client can run subsequent queries.
    let run_cancel = {
        let mut guard = client.cancel.lock();
        if guard.is_cancelled() {
            *guard = CancellationToken::new();
        }
        guard.clone()
    };

    let (envelope_params, clean_sql) = decode_named_params_envelope(sql)?;
    let effective_named: Cow<'_, [NamedParamValue]> =
        match (envelope_params.is_empty(), named.is_empty()) {
            (true, _) => Cow::Borrowed(named),
            (false, true) => Cow::Owned(envelope_params),
            (false, false) => {
                let mut merged = envelope_params;
                for (k, v) in named {
                    if let Some(existing) = merged.iter_mut().find(|(ek, _)| ek == k) {
                        existing.1 = v.clone();
                    } else {
                        merged.push((k.clone(), v.clone()));
                    }
                }
                Cow::Owned(merged)
            }
        };

    let sql = sqlly_intel::query::safety::apply_connection_policy_for(profile, clean_sql)?;
    if !effective_named.is_empty() {
        validate_named_values(&sql, &effective_named)?;
    }

    let statement_timeout = profile.statement_timeout().or(client.statement_timeout);
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;

    for statement in split_script(&sql) {
        if run_cancel.is_cancelled() {
            return Err(StudioError::QueryCancelled);
        }
        let query_id = uuid::Uuid::new_v4().to_string();
        *client.running.lock() = Some(query_id.clone());
        let _running_guard = RunningQueryGuard {
            running: &client.running,
        };
        let outcome = stream_statement(
            client,
            &statement,
            &query_id,
            statement_timeout,
            events,
            &mut streamer,
            &effective_named,
            progress,
            &run_cancel,
        )
        .await;
        drop(_running_guard);
        if !outcome? {
            break;
        }
    }
    streamer.finish().await
}

/// Stream one statement. `Ok(false)` means the row consumer dropped its
/// receiver and the script should stop.
#[allow(clippy::too_many_arguments)]
async fn stream_statement(
    client: &ClickHouseClient,
    text: &str,
    query_id: &str,
    statement_timeout: Option<Duration>,
    events: &EventBus,
    streamer: &mut QueryStreamer<'_>,
    named: &[NamedParamValue],
    progress: Option<&QueryProgressSender>,
    run_cancel: &CancellationToken,
) -> StudioResult<bool> {
    let stmt_started = Instant::now();

    // 1. Immediately publish the initial query_id so the UI can copy or cancel it.
    streamer.server_statistics(ServerStatistics {
        request_id: Some(query_id.to_string()),
        ..ServerStatistics::default()
    })?;

    let wait_end_of_query = !is_query_statement(text);
    let url_named = if named.is_empty() {
        Vec::new()
    } else {
        named::named_url_params(text, named)?
    };

    // 2. Spawn the per-statement `system.processes` watcher, scoped strictly to this statement.
    let tracker = Arc::new(parking_lot::Mutex::new(StatementProgressTracker::new(
        query_id.to_string(),
    )));
    let watcher = StatementWatcher::spawn(
        client.probe(),
        Arc::clone(&client.progress_permits),
        query_id.to_string(),
        Arc::clone(&tracker),
        events.clone(),
        streamer.session_id().clone(),
        progress.cloned(),
        run_cancel,
    );

    let response = send_streaming_request(
        client,
        text,
        query_id,
        wait_end_of_query,
        statement_timeout,
        &url_named,
        run_cancel,
    )
    .await?;

    let mut response = response;
    let mut parser = ResponseParser::new();
    let mut text_result_started = false;
    let mut text_batch: Vec<String> = Vec::new();

    loop {
        let chunk = tokio::select! {
            biased;
            _ = run_cancel.cancelled() => return Err(StudioError::QueryCancelled),
            chunk = response.chunk() => chunk,
            _ = flush_deadline(streamer.pending_flush_deadline()) => {
                streamer.flush_now().await;
                continue;
            }
        };
        let chunk = match chunk {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                // When ClickHouse throws a mid-stream exception (`TIMEOUT_EXCEEDED`,
                // `MEMORY_LIMIT_EXCEEDED`, `throwIf`, …), it writes `Code: N.
                // DB::Exception: …` in the final chunk and then closes the socket
                // without the HTTP `0\r\n\r\n` trailer so chunked decoders notice
                // truncation. Surface the buffered server exception first!
                if let Some(Line::ServerError(message)) = parser.finish() {
                    watcher.stop_and_join().await;
                    return Err(StudioError::QueryExecution(message));
                }
                watcher.stop_and_join().await;
                return Err(transport_error(client, err));
            }
        };
        for line in parser.push_bytes(&chunk) {
            if !handle_line(line, streamer, &mut text_result_started, &mut text_batch).await? {
                watcher.stop_and_join().await;
                return Ok(false);
            }
        }
    }

    if let Some(line) = parser.finish()
        && !handle_line(line, streamer, &mut text_result_started, &mut text_batch).await?
    {
        watcher.stop_and_join().await;
        return Ok(false);
    }

    if !flush_text_batch(streamer, &mut text_result_started, &mut text_batch).await? {
        watcher.stop_and_join().await;
        return Ok(false);
    }

    // 3. Stop and join the per-statement watcher BEFORE final summary emission
    // so a live tick can never race past the closing `live: false` summary.
    watcher.stop_and_join().await;

    // 4. Merge X-ClickHouse-Progress and X-ClickHouse-Summary monotonically
    // into the statement's high-water marks.
    let (final_stats, final_progress, written_rows, had_progress_counts) = {
        let mut guard = tracker.lock();
        for header_val in response
            .headers()
            .get_all("X-ClickHouse-Progress")
            .iter()
            .filter_map(|v| v.to_str().ok())
        {
            guard.observe_header(header_val);
        }
        if let Some(summary) = summary_header(&response) {
            guard.observe_header(&summary);
        }
        let client_ms = stmt_started.elapsed().as_secs_f64() * 1000.0;
        (
            guard.to_server_statistics(false, Some(client_ms)),
            guard.to_query_progress(),
            guard.written_rows(),
            guard.has_progress_counts(),
        )
    };

    if let Some(tx) = progress
        && had_progress_counts
    {
        let _ = tx.send(final_progress).await;
    }

    streamer.server_statistics(final_stats)?;

    if parser.has_header() || text_result_started {
        return Ok(true);
    }

    streamer.statement_completed(written_rows)?;
    Ok(true)
}

async fn send_streaming_request(
    client: &ClickHouseClient,
    text: &str,
    query_id: &str,
    wait_end_of_query: bool,
    statement_timeout: Option<Duration>,
    url_named: &[(String, String)],
    run_cancel: &CancellationToken,
) -> StudioResult<reqwest::Response> {
    let mut params = url_named.to_vec();
    if !client.readonly_mode.load(Ordering::Relaxed) {
        params.push(("send_progress_in_http_headers".to_string(), "1".to_string()));
    }
    let send = client
        .request_with(query_id, wait_end_of_query, statement_timeout, &params)
        .body(text.to_string())
        .send();
    let response = tokio::select! {
        biased;
        _ = run_cancel.cancelled() => return Err(StudioError::QueryCancelled),
        response = send => response.map_err(|e| transport_error(client, e))?,
    };
    let status = response.status().as_u16();
    if status == 200 {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    if !client.readonly_mode.load(Ordering::Relaxed) && is_readonly_setting_rejection(status, &body)
    {
        client.readonly_mode.store(true, Ordering::Relaxed);
        let retry_send = client
            .request_with(query_id, wait_end_of_query, statement_timeout, url_named)
            .body(text.to_string())
            .send();
        let retry_resp = tokio::select! {
            biased;
            _ = run_cancel.cancelled() => return Err(StudioError::QueryCancelled),
            response = retry_send => response.map_err(|e| transport_error(client, e))?,
        };
        let retry_status = retry_resp.status().as_u16();
        if retry_status == 200 {
            return Ok(retry_resp);
        }
        let retry_body = retry_resp.text().await.unwrap_or_default();
        return Err(response_error(retry_status, &retry_body));
    }
    Err(response_error(status, &body))
}

async fn flush_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending::<()>().await,
    }
}

async fn flush_text_batch(
    streamer: &mut QueryStreamer<'_>,
    text_result_started: &mut bool,
    text_batch: &mut Vec<String>,
) -> StudioResult<bool> {
    if text_batch.is_empty() {
        return Ok(true);
    }
    if !*text_result_started {
        streamer
            .begin_result_set(vec![ResultColumn {
                name: "output".to_string(),
                data_type: "String".to_string(),
                nullable: false,
            }])
            .await?;
        *text_result_started = true;
    }
    for line in text_batch.drain(..) {
        if !streamer.push_row(vec![CellValue::String(line)]).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn handle_line(
    line: Line,
    streamer: &mut QueryStreamer<'_>,
    text_result_started: &mut bool,
    text_batch: &mut Vec<String>,
) -> StudioResult<bool> {
    match line {
        Line::Header(columns) => {
            streamer.begin_result_set(columns).await?;
            Ok(true)
        }
        Line::Row(cells) => streamer.push_row(cells).await,
        Line::ServerError(message) => Err(StudioError::QueryExecution(message)),
        Line::Text(text) => {
            text_batch.push(text);
            if text_batch.len() >= TEXT_STREAM_BATCH_LINES {
                return flush_text_batch(streamer, text_result_started, text_batch).await;
            }
            Ok(true)
        }
    }
}

/// `SqlTransport` implementation for ClickHouse, usable with the shared
/// [`ConnectionService`].
#[derive(Debug, Clone, Default)]
pub struct ClickHouseTransport;

#[async_trait::async_trait]
impl SqlTransport for ClickHouseTransport {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let _client = open_client(profile).await?;
        Ok(())
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let client = open_client(profile).await?;
        let set = query_rows_on_client(&client, "SHOW DATABASES").await?;
        Ok(set
            .rows
            .into_iter()
            .filter_map(|row| match row.first() {
                Some(CellValue::String(name)) => Some(DatabaseSummary {
                    name: name.clone(),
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

fn explicit_authority_port(raw_url: &str) -> Option<u16> {
    let (_, rest) = raw_url.trim().split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    if hostport.starts_with('[') {
        let close = hostport.find(']')?;
        let after = hostport[close + 1..].strip_prefix(':')?;
        return after.parse::<u16>().ok();
    }
    let (_, port_str) = hostport.rsplit_once(':')?;
    port_str.parse::<u16>().ok()
}

/// Build a ClickHouse profile from a URL of the form
/// `http[s]://user:password@host:port/database` or
/// `clickhouse[s]://user:password@host:port/database`.
///
/// Missing pieces fall back to the `default` user, no password, port `8123`
/// for plaintext (`http` / `clickhouse`) or `8443` for TLS (`https` /
/// `clickhouses`), and strict certificate verification (`TlsMode::VerifyFull`,
/// `trust_server_certificate = false`) when encrypted.
pub fn profile_from_url(name: &str, url: &str) -> StudioResult<ConnectionProfile> {
    let trimmed = url.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| StudioError::InvalidProfile(format!("invalid ClickHouse URL: {e}")))?;
    let https = match parsed.scheme() {
        "http" | "clickhouse" => false,
        "https" | "clickhouses" => true,
        other => {
            return Err(StudioError::InvalidProfile(format!(
                "unsupported ClickHouse URL scheme '{other}'"
            )));
        }
    };
    let host = parsed.host_str().ok_or_else(|| {
        StudioError::InvalidProfileMessage(sqlly_core::DisplayMessage::new(
            "services.clickhouse.errors.no_host",
            "ClickHouse URL has no host",
        ))
    })?;
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let username = if parsed.username().is_empty() {
        "default".to_string()
    } else {
        percent_decode(parsed.username())
    };
    let password = parsed.password().map(percent_decode).unwrap_or_default();
    let mut profile = ConnectionProfile::sql_login(
        name,
        host,
        username,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: password,
        },
    );
    profile.database_type = sqlly_core::DatabaseType::ClickHouse;
    let default_port = if https {
        DEFAULT_TLS_PORT
    } else {
        DEFAULT_PORT
    };
    profile.port = parsed
        .port()
        .or_else(|| explicit_authority_port(trimmed))
        .unwrap_or(default_port);
    profile.database = Some(parsed.path().trim_matches('/').to_string()).filter(|s| !s.is_empty());
    profile.encrypt = https;
    profile.trust_server_certificate = false;
    profile.tls_mode = if https {
        TlsMode::VerifyFull
    } else {
        TlsMode::Disable
    };
    profile.timeout_seconds = profile.timeout_seconds.max(30);
    Ok(profile)
}

fn percent_decode(value: &str) -> String {
    let mut out = Vec::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The live-test profile from `SQLLY_CLICKHOUSE_URL`, or `None` so tests
/// self-skip on a checkout without a server.
pub fn live_profile_from_env(name: &str) -> Option<ConnectionProfile> {
    let url = std::env::var("SQLLY_CLICKHOUSE_URL").ok()?;
    match profile_from_url(name, &url) {
        Ok(profile) => Some(profile),
        Err(error) => {
            eprintln!("SQLLY_CLICKHOUSE_URL is not usable: {error}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, EventPayload};

    /// The table lists for AI agents tell a missing right by its code.
    #[test]
    fn a_missing_right_comes_as_a_sign_in_error_with_its_code() {
        let body = "Code: 497. DB::Exception: a: Not enough privileges. (ACCESS_DENIED)";
        let error = response_error(403, body);
        assert!(matches!(&error, StudioError::Authentication(text) if text == body));
    }

    #[test]
    fn params_skip_placeholders_inside_backslash_escaped_identifiers_comments_and_heredocs() {
        let sql = "SELECT \"a\\\"?\", `b\\`?`, $tag$? and 'unclosed?$tag$, #! ? comment\n\
                   /* outer ? /* nested ? */ still ? */ # ? line comment\n\
                   FROM t WHERE #not_comment = ? AND x = ?";
        let bound =
            bind_params(sql, &[SqlParam::I64(1), SqlParam::I64(7)]).expect("two real placeholders");
        assert!(
            bound.ends_with("FROM t WHERE #not_comment = 1 AND x = 7"),
            "{bound}"
        );
    }

    #[test]
    fn params_bind_as_literals_outside_quotes() {
        let sql = "INSERT INTO `we?ird` (`a`, \"b?\", c) VALUES (?, 'x?y', ?, ?, ?, ?)";
        let bound = bind_params(
            sql,
            &[
                SqlParam::I64(7),
                SqlParam::String("o'b\\c".into()),
                SqlParam::Null,
                SqlParam::Bool(true),
                SqlParam::Bytes(vec![0xDE, 0xAD]),
            ],
        )
        .unwrap();
        assert_eq!(
            bound,
            "INSERT INTO `we?ird` (`a`, \"b?\", c) VALUES (7, 'x?y', 'o''b\\\\c', NULL, true, unhex('DEAD'))"
        );
        assert_eq!(param_literal(&SqlParam::F64(1.5)), "1.5");
        assert_eq!(param_literal(&SqlParam::F64(2.0)), "2.0");
        assert_eq!(param_literal(&SqlParam::F64(f64::NAN)), "nan");
        assert_eq!(param_literal(&SqlParam::F64(f64::NEG_INFINITY)), "-inf");
        let tricky = bind_params("SELECT 'it''s ?', 'a\\'? ', ?", &[SqlParam::I64(1)]).unwrap();
        assert_eq!(tricky, "SELECT 'it''s ?', 'a\\'? ', 1");
        assert!(bind_params("VALUES (?, ?)", &[SqlParam::I64(1)]).is_err());
        assert!(bind_params("VALUES (?)", &[SqlParam::I64(1), SqlParam::I64(2)]).is_err());
    }

    fn profile() -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "ch",
            "ch.example.com",
            "analyst",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".into(),
            },
        );
        p.database_type = DatabaseType::ClickHouse;
        p.port = 8123;
        p
    }

    fn dummy_client() -> ClickHouseClient {
        let tls = crate::pg::rustls_config(&profile(), TlsMode::VerifyFull).unwrap();
        ClickHouseClient {
            http: reqwest::Client::builder()
                .tls_backend_preconfigured(tls)
                .build()
                .unwrap(),
            base_url: "http://ch.example.com:8123/".into(),
            server_host: "ch.example.com".into(),
            user: "analyst".into(),
            password: "pw".into(),
            database: Some("db".into()),
            session_id: "s1".into(),
            statement_timeout: None,
            readonly_mode: AtomicBool::new(false),
            progress_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_WATCHERS)),
            running: Arc::new(parking_lot::Mutex::new(None)),
            cancel: Arc::new(parking_lot::Mutex::new(CancellationToken::new())),
        }
    }

    #[test]
    fn requests_leave_result_overflow_settings_to_the_server_and_apply_statement_timeout() {
        let client = dummy_client();
        let forbidden = |key: &str| {
            key.contains("overflow_mode") || key.starts_with("max_result_") || key == "readonly"
        };
        for wait in [false, true] {
            let request = client.request_with("q1", wait, None, &[]).build().unwrap();
            let keys: Vec<String> = request
                .url()
                .query_pairs()
                .map(|(k, _)| k.into_owned())
                .collect();
            assert!(keys.contains(&"default_format".to_string()), "{keys:?}");
            assert!(
                !keys.contains(&"max_execution_time".to_string()),
                "{keys:?}"
            );
            for key in &keys {
                assert!(!forbidden(key), "request overrides server setting {key}");
            }
        }

        // When statement_timeout > 0s, max_execution_time=<secs> and reqwest timeout (limit + 5s) are set.
        let timed = client
            .request_with("q1", false, Some(Duration::from_secs(12)), &[])
            .build()
            .unwrap();
        let pairs: Vec<(String, String)> = timed
            .url()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(
            pairs.contains(&("max_execution_time".to_string(), "12".to_string())),
            "{pairs:?}"
        );
        assert_eq!(timed.timeout(), Some(&Duration::from_secs(17)));

        let params = vec![
            ("param_limit".to_string(), "10".to_string()),
            ("param_name".to_string(), "x".to_string()),
            ("send_progress_in_http_headers".to_string(), "1".to_string()),
        ];
        let request = client
            .request_with("q1", false, None, &params)
            .build()
            .unwrap();
        let keys: Vec<String> = request
            .url()
            .query_pairs()
            .map(|(k, _)| k.into_owned())
            .collect();
        for key in &keys {
            assert!(!forbidden(key), "request overrides server setting {key}");
        }
        assert!(keys.contains(&"param_limit".to_string()));
    }

    #[test]
    fn tunnelled_https_target_preserves_remote_sni_and_resolves_to_local_loopback() {
        let mut p = profile();
        p.server = "abc.us-east-1.aws.clickhouse.cloud".into();
        p.port = 8443;
        p.encrypt = true;
        p.tls_mode = TlsMode::VerifyFull;

        let target = endpoint_target_for(&p, "127.0.0.1", 54321);
        assert_eq!(
            target.base_url,
            "https://abc.us-east-1.aws.clickhouse.cloud:54321/"
        );
        assert!(target.no_proxy);
        assert_eq!(
            target.dns_override,
            Some((
                "abc.us-east-1.aws.clickhouse.cloud".to_string(),
                "127.0.0.1:54321".parse().unwrap(),
            ))
        );

        // Direct connection uses no DNS override.
        let direct = endpoint_target_for(&p, "abc.us-east-1.aws.clickhouse.cloud", 8443);
        assert_eq!(
            direct.base_url,
            "https://abc.us-east-1.aws.clickhouse.cloud:8443/"
        );
        assert_eq!(direct.dns_override, None);
    }

    #[tokio::test]
    async fn transport_errors_redact_url_query_params_and_credentials() {
        let mut client = dummy_client();
        client.base_url =
            "http://user:topsecretpw@127.0.0.1:1/default?param_secret=my_api_key".into();
        let err = client
            .http
            .post("http://user:topsecretpw@127.0.0.1:1/default?param_secret=my_api_key")
            .timeout(Duration::from_millis(200))
            .send()
            .await
            .unwrap_err();
        let mapped = transport_error(&client, err).to_string();
        assert!(
            !mapped.contains("my_api_key")
                && !mapped.contains("param_secret")
                && !mapped.contains("topsecretpw"),
            "leaked secret in transport error: {mapped}"
        );
    }

    #[test]
    fn kill_query_sql_is_scoped_to_current_user_and_escapes_id() {
        assert_eq!(
            kill_query_sql("q'1\\2", true),
            "KILL QUERY WHERE query_id = 'q\\'1\\\\2' AND user = currentUser() SYNC FORMAT Null"
        );
        assert_eq!(
            kill_query_sql("q1", false),
            "KILL QUERY WHERE query_id = 'q1' AND user = currentUser() ASYNC FORMAT Null"
        );
    }

    #[test]
    fn base_url_follows_tls_mode_and_brackets_ipv6() {
        let mut p = profile();
        p.encrypt = false;
        assert_eq!(
            base_url_for(&p, "ch.example.com", 8123),
            "http://ch.example.com:8123/"
        );
        p.encrypt = true;
        assert_eq!(
            base_url_for(&p, "ch.example.com", 8443),
            "https://ch.example.com:8443/"
        );
        p.tls_mode = TlsMode::Disable;
        assert_eq!(base_url_for(&p, "::1", 0), "http://[::1]:8123/");
        p.tls_mode = TlsMode::Require;
        assert_eq!(base_url_for(&p, "[::1]", 0), "https://[::1]:8443/");
        assert_eq!(base_url_for(&p, "[::1]", 9000), "https://[::1]:9000/");
    }

    #[test]
    fn credentials_default_the_user_and_reject_foreign_auth() {
        let (user, password) = credentials(&profile()).unwrap();
        assert_eq!((user.as_str(), password.as_str()), ("analyst", "pw"));
        let mut blank = profile();
        blank.authentication = AuthenticationType::SqlLogin {
            username: String::new(),
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        };
        assert_eq!(
            credentials(&blank).unwrap(),
            ("default".to_string(), String::new())
        );
        let mut entra = profile();
        entra.authentication = AuthenticationType::EntraBrowser;
        assert!(matches!(
            credentials(&entra),
            Err(StudioError::InvalidProfile(_))
        ));
        let mut integrated = profile();
        integrated.authentication = AuthenticationType::Integrated;
        assert!(matches!(
            credentials(&integrated),
            Err(StudioError::NotImplemented(_))
        ));
    }

    #[test]
    fn profile_from_url_enforces_verify_full_and_8443_on_tls_urls() {
        let p =
            profile_from_url("live", "http://default:s%40lly@127.0.0.1:8123/analytics").unwrap();
        assert_eq!(p.database_type, DatabaseType::ClickHouse);
        assert_eq!(p.server, "127.0.0.1");
        assert_eq!(p.port, 8123);
        assert_eq!(p.database.as_deref(), Some("analytics"));
        assert!(!p.encrypt);
        assert!(!p.trust_server_certificate);
        assert_eq!(p.tls_mode, TlsMode::Disable);
        match &p.authentication {
            AuthenticationType::SqlLogin {
                username,
                secret_ref,
            } => {
                assert_eq!(username, "default");
                assert_eq!(secret_ref.key, "s@lly");
            }
            other => panic!("{other:?}"),
        }

        let bare_https = profile_from_url("cloud", "https://xyz.clickhouse.cloud").unwrap();
        assert_eq!(bare_https.server, "xyz.clickhouse.cloud");
        assert_eq!(bare_https.port, DEFAULT_TLS_PORT);
        assert!(bare_https.database.is_none());
        assert!(bare_https.encrypt);
        assert!(!bare_https.trust_server_certificate);
        assert_eq!(bare_https.tls_mode, TlsMode::VerifyFull);

        let chs = profile_from_url("chs", "clickhouses://analyst:pw@ch.example.com/prod").unwrap();
        assert_eq!(chs.port, DEFAULT_TLS_PORT);
        assert_eq!(chs.database.as_deref(), Some("prod"));
        assert!(chs.encrypt);
        assert!(!chs.trust_server_certificate);
        assert_eq!(chs.tls_mode, TlsMode::VerifyFull);

        let bare_http = profile_from_url("plain", "clickhouse://ch.example.com").unwrap();
        assert_eq!(bare_http.port, DEFAULT_PORT);
        assert!(!bare_http.encrypt);
        assert!(!bare_http.trust_server_certificate);
        assert_eq!(bare_http.tls_mode, TlsMode::Disable);

        assert!(profile_from_url("x", "mysql://h").is_err());
        assert!(profile_from_url("x", "not a url").is_err());
    }

    #[test]
    fn response_errors_classify_authentication() {
        assert!(matches!(
            response_error(
                403,
                "Code: 516. DB::Exception: default: Authentication failed (AUTHENTICATION_FAILED)"
            ),
            StudioError::Authentication(_)
        ));
        assert!(matches!(
            response_error(400, "Code: 62. DB::Exception: Syntax error"),
            StudioError::QueryExecution(text) if text.starts_with("Code: 62")
        ));
    }

    /// Live: connect, list databases, stream 100k rows progressively, map
    /// every type family, run Map literals and heredoc regexes, stream explicit
    /// FORMAT CSV in bounded batches, count DDL/INSERT rows, cancel a slow
    /// query, and reuse the cancelled client for a subsequent query.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_streams_types_counts_and_cancels() {
        let Some(profile) = live_profile_from_env("clickhouse-live") else {
            eprintln!("skipping: SQLLY_CLICKHOUSE_URL not set");
            return;
        };
        let transport = ClickHouseTransport;
        transport.test_connection(&profile).await.unwrap();
        let dbs = transport.list_databases(&profile).await.unwrap();
        assert!(dbs.iter().any(|d| d.name == "system"), "{dbs:?}");

        let mut wrong = profile.clone();
        wrong.authentication = AuthenticationType::SqlLogin {
            username: "default".into(),
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "definitely-wrong".into(),
            },
        };
        match open_client(&wrong).await {
            Err(StudioError::Authentication(text)) => assert!(text.contains("Authentication")),
            Err(other) => panic!("expected an authentication error, got {other:?}"),
            Ok(_) => panic!("a wrong password must not connect"),
        }

        let client = open_client(&profile).await.unwrap();

        // Map literals (in VALUES) and `$tag$...$tag$` heredoc regexes with `{n,m}`
        // quantifiers must execute cleanly without client-side `{` rejection.
        let events = EventBus::new(64);
        let mut sub = events.subscribe();
        execute_on_client(
            &client,
            &profile,
            "CREATE TEMPORARY TABLE sqlly_tmp_mp (m Map(String, UInt8), a Map(String, Array(UInt8)));\n\
             INSERT INTO sqlly_tmp_mp VALUES ({'a': 1, 'b': 2}, {'k': [1, 2]});\n\
             SELECT m, a, match('123', $re$^\\d{1,3}$re$) AS matched FROM sqlly_tmp_mp;\n\
             DROP TEMPORARY TABLE sqlly_tmp_mp",
            &events,
            None,
        )
        .await
        .unwrap();
        let mut map_rows = Vec::new();
        while let Ok(ev) = sub.try_recv() {
            if let EventPayload::Rows { rows, .. } = ev.payload {
                map_rows.extend(rows);
            }
        }
        assert_eq!(map_rows.len(), 1);
        assert_eq!(
            map_rows[0][0],
            CellValue::String("{\"a\":1,\"b\":2}".into())
        );
        assert_eq!(map_rows[0][1], CellValue::String("{\"k\":[1,2]}".into()));
        assert_eq!(map_rows[0][2], CellValue::I64(1));

        // 100k rows stream through the bounded channel in several batches.
        let events = EventBus::new(128);
        let mut sub = events.subscribe();
        let (tx, mut rx) = sqlly_core::row_channel(8);
        let drain = tokio::spawn(async move {
            let mut total = 0usize;
            let mut batches = 0usize;
            while let Some(batch) = rx.recv().await {
                total += batch.rows.len();
                batches += 1;
            }
            (total, batches)
        });
        execute_on_client(
            &client,
            &profile,
            "SELECT number FROM numbers(100000)",
            &events,
            Some(&tx),
        )
        .await
        .unwrap();
        drop(tx);
        let (total, batches) = drain.await.unwrap();
        assert_eq!(total, 100_000);
        assert!(
            batches > 100,
            "rows must arrive in many batches, got {batches}"
        );
        let mut saw_columns = false;
        let mut saw_stats = false;
        while let Ok(event) = sub.try_recv() {
            match event.payload {
                EventPayload::ResultSetStarted { columns, .. } => {
                    assert_eq!(columns[0].name, "number");
                    assert_eq!(columns[0].data_type, "UInt64");
                    saw_columns = true;
                }
                EventPayload::ServerStatistics { statistics, .. } => {
                    assert!(statistics.request_id.is_some());
                    saw_stats = true;
                }
                _ => {}
            }
        }
        assert!(saw_columns);
        assert!(saw_stats);

        // Explicit user `FORMAT CSV` streams in bounded batches without dropping lines.
        let csv_events = EventBus::new(64);
        let _csv_sub = csv_events.subscribe();
        let (csv_tx, mut csv_rx) = sqlly_core::row_channel(8);
        let csv_drain = tokio::spawn(async move {
            let mut total = 0usize;
            while let Some(batch) = csv_rx.recv().await {
                total += batch.rows.len();
            }
            total
        });
        execute_on_client(
            &client,
            &profile,
            "SELECT number FROM numbers(1200) FORMAT CSV",
            &csv_events,
            Some(&csv_tx),
        )
        .await
        .unwrap();
        drop(csv_tx);
        assert_eq!(csv_drain.await.unwrap(), 1200);

        // Every type family maps into the grid.
        let set = query_rows_on_client(
            &client,
            "SELECT toInt8(-1) AS i8, toUInt64(18446744073709551615) AS u64, toInt128(-7) AS i128, \
             toFloat64(1.5) AS f, toDecimal64(-1.25, 4) AS d, 'x' AS s, toFixedString('ab', 4) AS fs, \
             toDate('2020-01-02') AS dt, toDateTime64('2020-01-01 10:11:12.123', 3, 'UTC') AS dt64, \
             toUUID('61f0c404-5cb3-11e7-907b-a6006ad3dba0') AS u, true AS b, \
             CAST('x', 'Enum8(''x'' = 1, ''y'' = 2)') AS e, toNullable(NULL) AS n, \
             CAST('a', 'LowCardinality(String)') AS lc, [1, 2] AS arr, (1, 'a') AS tup, \
             map('k', 1) AS m, toIPv4('1.2.3.4') AS ip4, toIPv6('::1') AS ip6, 0/0 AS nan",
        )
        .await
        .unwrap();
        let row = &set.rows[0];
        let by_name = |name: &str| {
            let idx = set.columns.iter().position(|c| c.name == name).unwrap();
            row[idx].clone()
        };
        assert_eq!(by_name("i8"), CellValue::I64(-1));
        assert_eq!(
            by_name("u64"),
            CellValue::String("18446744073709551615".into())
        );
        assert_eq!(by_name("i128"), CellValue::I64(-7));
        assert_eq!(by_name("f"), CellValue::F64(1.5));
        assert_eq!(by_name("d"), CellValue::String("-1.25".into()));
        assert_eq!(by_name("s"), CellValue::String("x".into()));
        assert_eq!(by_name("fs"), CellValue::String("ab\u{0}\u{0}".into()));
        assert_eq!(by_name("dt"), CellValue::String("2020-01-02".into()));
        assert_eq!(
            by_name("dt64"),
            CellValue::String("2020-01-01 10:11:12.123".into())
        );
        assert_eq!(
            by_name("u"),
            CellValue::String("61f0c404-5cb3-11e7-907b-a6006ad3dba0".into())
        );
        assert_eq!(by_name("b"), CellValue::Bool(true));
        assert_eq!(by_name("e"), CellValue::String("x".into()));
        assert_eq!(by_name("n"), CellValue::Null);
        assert_eq!(by_name("lc"), CellValue::String("a".into()));
        assert_eq!(by_name("arr"), CellValue::String("[1,2]".into()));
        assert_eq!(by_name("tup"), CellValue::String("[1,\"a\"]".into()));
        assert_eq!(by_name("m"), CellValue::String("{\"k\":1}".into()));
        assert_eq!(by_name("ip4"), CellValue::String("1.2.3.4".into()));
        assert_eq!(by_name("ip6"), CellValue::String("::1".into()));
        assert_eq!(by_name("nan"), CellValue::String("nan".into()));
        let nullable = set.columns.iter().find(|c| c.name == "n").unwrap();
        assert!(nullable.nullable);

        // DDL reports 0, INSERT reports the written rows (and preserves written_rows > 0
        // in final ServerStatistics even when read_rows == 0).
        let table = format!("sqlly_live_{}", uuid::Uuid::new_v4().simple());
        let events = EventBus::new(128);
        let mut sub = events.subscribe();
        execute_on_client(
            &client,
            &profile,
            &format!(
                "CREATE TABLE {table} (id UInt32, v String) ENGINE = MergeTree ORDER BY id;\n\
                 INSERT INTO {table} VALUES (1, 'a'), (2, 'b');\n\
                 INSERT INTO {table} SELECT number + 10, toString(number) FROM numbers(1232);\n\
                 SELECT count() AS n FROM {table};\n\
                 DROP TABLE {table}"
            ),
            &events,
            None,
        )
        .await
        .unwrap();
        let mut counts = Vec::new();
        let mut rows = Vec::new();
        let mut stats_events = Vec::new();
        while let Ok(event) = sub.try_recv() {
            match event.payload {
                EventPayload::RowCount { rows_affected, .. } => counts.push(rows_affected),
                EventPayload::Rows { rows: r, .. } => rows.extend(r),
                EventPayload::ServerStatistics { statistics, .. } => stats_events.push(statistics),
                _ => {}
            }
        }
        assert_eq!(counts, vec![0, 2, 1232, 0, 1], "{counts:?}");
        assert_eq!(rows, vec![vec![CellValue::I64(1234)]]);
        // The VALUES insert records rows_written == 2 and bytes_written > 0 in its final summary.
        assert!(
            stats_events
                .iter()
                .any(|s| s.rows_written == Some(2) && s.bytes_written.is_some_and(|b| b > 0)),
            "expected VALUES insert ServerStatistics with rows_written=2: {stats_events:?}"
        );

        let bus = EventBus::new(64);
        let _keep = bus.subscribe();
        let err = execute_on_client(&client, &profile, "SELECT bad syntax here", &bus, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Syntax error"), "{err}");

        // Statement timeout (`max_execution_time`): stops a slow query promptly.
        let mut timed_profile = profile.clone();
        timed_profile.statement_timeout_seconds = Some(1);
        let timeout_err = execute_on_client(
            &client,
            &timed_profile,
            "SELECT sleepEachRow(0.05) FROM numbers(100) SETTINGS max_block_size = 1",
            &bus,
            None,
        )
        .await
        .unwrap_err();
        assert!(
            timeout_err.to_string().contains("TIMEOUT_EXCEEDED")
                || timeout_err.to_string().contains("timed out"),
            "unexpected timeout error: {timeout_err}"
        );

        // Cancel: a slow query stops promptly via scoped KILL QUERY SYNC, AND the
        // cancelled client resets its cancellation token so subsequent queries run!
        let slow = open_client(&profile).await.unwrap();
        let handle = cancel_handle(&slow);
        let started = Instant::now();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            handle.cancel().await
        });
        let result = execute_on_client(
            &slow,
            &profile,
            "SELECT sleepEachRow(0.5) FROM numbers(40) SETTINGS max_block_size = 1",
            &bus,
            None,
        )
        .await;
        assert!(
            matches!(result, Err(StudioError::QueryCancelled)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        canceller.await.unwrap().unwrap();

        let running = query_scalar_on_client(
            &client,
            "SELECT count() FROM system.processes WHERE query LIKE '%sleepEachRow(0.5)%' AND query NOT LIKE '%system.processes%'",
        )
        .await
        .unwrap();
        assert_eq!(running.as_deref(), Some("0"));

        // Reuse the SAME cancelled `slow` client for a fresh query!
        let reuse_bus = EventBus::new(32);
        let mut reuse_sub = reuse_bus.subscribe();
        execute_on_client(&slow, &profile, "SELECT 42 AS ok", &reuse_bus, None)
            .await
            .expect("cancelled client must be reusable for subsequent queries");
        let mut reuse_rows = Vec::new();
        while let Ok(ev) = reuse_sub.try_recv() {
            if let EventPayload::Rows { rows, .. } = ev.payload {
                reuse_rows.extend(rows);
            }
        }
        assert_eq!(reuse_rows, vec![vec![CellValue::I64(42)]]);
    }

    /// Live: `EventPayload::ServerStatistics` + `progress_channel` during a
    /// 1.5 s multi-block query, `probe_capabilities` (including locked-down
    /// and `readonly = 1` roles), and `{name:Type}` parameters (including
    /// `/* sqlly:ch_params ... */` envelopes, `Array(String)`, and repeated
    /// placeholders).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_progress_capabilities_and_named_params() {
        let Some(profile) = live_profile_from_env("clickhouse-live") else {
            eprintln!("skipping: SQLLY_CLICKHOUSE_URL not set");
            return;
        };
        let client = open_client(&profile).await.unwrap();

        // Capability probe on self-hosted container returns schema_version = 1 and SelfManaged.
        let caps = probe_capabilities(&client, Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(caps.schema_version, 1);
        let version_text = query_scalar_on_client(&client, "SELECT version()")
            .await
            .unwrap()
            .unwrap();
        assert!(version_text.starts_with(&caps.version.to_string()));
        if profile
            .server
            .to_ascii_lowercase()
            .ends_with(".clickhouse.cloud")
        {
            assert_eq!(caps.is_cloud, CloudDisposition::Cloud);
        } else {
            assert_eq!(caps.is_cloud, CloudDisposition::SelfManaged);
        }

        // Progress: `SELECT sleepEachRow(0.001) FROM numbers(1500) SETTINGS max_block_size = 250`
        // sleeps ~0.25 s per block (~1.5 s total), staying well below ClickHouse's 3 s
        // `function_sleep_max_microseconds_per_block` ceiling while producing live ticks.
        let (tx, mut rx) = progress_channel(64);
        let (row_tx, mut row_rx) = sqlly_core::row_channel(16);
        let events = EventBus::new(128);
        let mut stats_sub = events.subscribe();
        let drain_rows = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(batch) = row_rx.recv().await {
                count += batch.rows.len();
            }
            count
        });
        let collect = tokio::spawn(async move {
            let mut samples = Vec::new();
            while let Some(progress) = rx.recv().await {
                samples.push(progress);
            }
            samples
        });
        execute_on_client_with_progress(
            &client,
            &profile,
            "SELECT sleepEachRow(0.001) FROM numbers(1500) SETTINGS max_block_size = 250",
            &events,
            Some(&row_tx),
            &tx,
        )
        .await
        .unwrap();
        drop(row_tx);
        drop(tx);
        assert_eq!(drain_rows.await.unwrap(), 1500);
        let samples = collect.await.unwrap();
        assert!(
            samples.len() >= 2,
            "expected live + final progress snapshots, got {}",
            samples.len()
        );
        for pair in samples.windows(2) {
            assert!(pair[1].read_rows >= pair[0].read_rows, "{samples:?}");
            assert!(pair[1].read_bytes >= pair[0].read_bytes, "{samples:?}");
            assert!(pair[1].elapsed_ms >= pair[0].elapsed_ms, "{samples:?}");
        }
        for sample in &samples {
            if let Some(total) = sample.total_rows {
                assert!(total >= sample.read_rows, "{sample:?}");
            }
        }

        // Verify `EventPayload::ServerStatistics` events on the EventBus:
        // 1) Initial immediate `request_id`-only event,
        // 2) Monotonic `live: true` ticks,
        // 3) Final `live: false` summary with `rows_scanned == Some(1500)`.
        let mut bus_stats = Vec::new();
        while let Ok(ev) = stats_sub.try_recv() {
            if let EventPayload::ServerStatistics { statistics, .. } = ev.payload {
                bus_stats.push(statistics);
            }
        }
        assert!(
            bus_stats.len() >= 3,
            "expected initial + live + final ServerStatistics events, got {bus_stats:?}"
        );
        let first_qid = bus_stats[0]
            .request_id
            .clone()
            .expect("initial ServerStatistics must carry request_id");
        assert!(
            bus_stats[0].raw_json.is_empty(),
            "first ServerStatistics is the immediate query_id announcement"
        );
        let mut scanned_seq = Vec::new();
        let mut saw_live_tick = false;
        for stat in &bus_stats[1..] {
            assert_eq!(stat.request_id.as_deref(), Some(first_qid.as_str()));
            if let Some(rows) = stat.rows_scanned {
                scanned_seq.push(rows);
            }
            let raw: serde_json::Value = serde_json::from_str(&stat.raw_json).unwrap();
            assert_eq!(raw["source"], "clickhouse");
            assert_eq!(raw["query_id"], first_qid);
            if raw["live"] == true {
                saw_live_tick = true;
            }
        }
        assert!(
            saw_live_tick,
            "expected at least one live=true ServerStatistics tick: {bus_stats:?}"
        );
        for pair in scanned_seq.windows(2) {
            assert!(
                pair[1] >= pair[0],
                "ServerStatistics.rows_scanned regressed: {scanned_seq:?}"
            );
        }
        let last_stat = bus_stats.last().unwrap();
        let last_raw: serde_json::Value = serde_json::from_str(&last_stat.raw_json).unwrap();
        assert_eq!(last_raw["live"], false);
        assert_eq!(last_stat.rows_scanned, Some(1500));

        // Verify `log_queries=0` + `/* sqlly:health */` on watcher polls never
        // pollutes `system.query_log` for normal (non-readonly) connections.
        let _ = execute_batch_on_client(&client, "SYSTEM FLUSH LOGS").await;
        let polluted = query_scalar_on_client(
            &client,
            &format!(
                "SELECT count() FROM system.query_log \
                 WHERE query LIKE '%/* sqlly:health */%' AND query LIKE '%{first_qid}%'"
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            polluted.as_deref(),
            Some("0"),
            "progress watcher polls must not pollute system.query_log"
        );

        // Named parameters, materialized: numbers, strings, Array(String) with quotes,
        // Enum8 with `}` inside literal, repeated placeholders, dates, NULL, and raw Bytes.
        let set = query_rows_named_on_client(
            &client,
            "SELECT {v:UInt8} + { v : UInt8 } AS a, {s:String} AS s, {arr:Array(String)} AS arr, \
             {e:Enum8('a}b' = 1, 'c' = 2)} AS e, {d:Date} AS d, {n:Nullable(String)} AS n, \
             hex({raw:FixedString(2)}) AS raw_hex",
            &[
                ("v".to_string(), SqlParam::I64(21)),
                ("s".to_string(), SqlParam::String("it's 'quoted'".into())),
                ("arr".to_string(), SqlParam::String("['it\\'s']".into())),
                ("e".to_string(), SqlParam::String("a}b".into())),
                ("d".to_string(), SqlParam::String("2026-07-06".into())),
                ("n".to_string(), SqlParam::Null),
                ("raw".to_string(), SqlParam::Bytes(vec![0xDE, 0xAD])),
            ],
        )
        .await
        .unwrap();
        assert_eq!(set.rows.len(), 1);
        let row = &set.rows[0];
        let by_name = |name: &str| {
            let idx = set.columns.iter().position(|c| c.name == name).unwrap();
            row[idx].clone()
        };
        assert_eq!(by_name("a"), CellValue::I64(42));
        assert_eq!(by_name("s"), CellValue::String("it's 'quoted'".into()));
        assert_eq!(by_name("arr"), CellValue::String("[\"it's\"]".into()));
        assert_eq!(by_name("e"), CellValue::String("a}b".into()));
        assert_eq!(by_name("d"), CellValue::String("2026-07-06".into()));
        assert_eq!(by_name("n"), CellValue::Null);
        assert_eq!(by_name("raw_hex"), CellValue::String("DEAD".into()));

        // `/* sqlly:ch_params <json> */` envelope through `execute_on_client` (the path used
        // by sqlly-services, sqlly-cli engine, and sqlly-bridge).
        let env_sql = encode_named_params_envelope(
            &[
                ("lim".to_string(), SqlParam::I64(3)),
                (
                    "note".to_string(),
                    SqlParam::String("safe */ /* text".into()),
                ),
            ],
            "SELECT number, {note:String} AS note FROM numbers({lim:UInt64})",
        );
        let env_bus = EventBus::new(64);
        let mut env_sub = env_bus.subscribe();
        execute_on_client(&client, &profile, &env_sql, &env_bus, None)
            .await
            .unwrap();
        let mut env_rows = Vec::new();
        while let Ok(ev) = env_sub.try_recv() {
            if let EventPayload::Rows { rows, .. } = ev.payload {
                env_rows.extend(rows);
            }
        }
        assert_eq!(env_rows.len(), 3);
        assert_eq!(env_rows[0][1], CellValue::String("safe */ /* text".into()));

        // Injection: a nasty string value stays data.
        let set = query_rows_named_on_client(
            &client,
            "SELECT {s:String} AS s",
            &[(
                "s".to_string(),
                SqlParam::String("'); DROP TABLE users; --".into()),
            )],
        )
        .await
        .unwrap();
        assert_eq!(
            set.rows[0][0],
            CellValue::String("'); DROP TABLE users; --".into())
        );

        // Statement path: written-row count with a typed parameter.
        let table = format!("sqlly_named_{}", uuid::Uuid::new_v4().simple());
        execute_batch_on_client(
            &client,
            &format!("CREATE TABLE {table} (id UInt32, v String) ENGINE = MergeTree ORDER BY id"),
        )
        .await
        .unwrap();
        let inserted = execute_named_on_client(
            &client,
            &format!("INSERT INTO {table} VALUES (1, {{v:String}})"),
            &[("v".to_string(), SqlParam::String("typed".into()))],
        )
        .await
        .unwrap();
        assert_eq!(inserted, 1);
        execute_batch_on_client(&client, &format!("DROP TABLE {table}"))
            .await
            .unwrap();

        // Locked-down `readonly = 1` role with ACCESS_DENIED on `system.tables` and
        // `system.processes`: `open_client`, `probe_capabilities`, and `execute_on_client`
        // all succeed cleanly without failing on READONLY or ACCESS_DENIED.
        let ro_user = format!("sqlly_ro_{}", uuid::Uuid::new_v4().simple());
        execute_batch_on_client(
            &client,
            &format!(
                "CREATE USER {ro_user} IDENTIFIED WITH plaintext_password BY 'ropw' SETTINGS readonly = 1;\n\
                 REVOKE ALL ON *.* FROM {ro_user};\n\
                 GRANT SELECT ON system.numbers TO {ro_user}"
            ),
        )
        .await
        .unwrap();
        let mut ro_profile = profile.clone();
        ro_profile.authentication = AuthenticationType::SqlLogin {
            username: ro_user.clone(),
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "ropw".into(),
            },
        };
        let ro_client = open_client(&ro_profile).await.unwrap();
        let ro_caps = probe_capabilities(&ro_client, Duration::from_secs(5))
            .await
            .expect("probe_capabilities must tolerate ACCESS_DENIED on sub-probes");
        assert_eq!(ro_caps.version, caps.version);
        assert!(!ro_caps.supports_lightweight_update);
        assert!(!ro_caps.supports_lightweight_delete);

        let ro_bus = EventBus::new(32);
        let _ro_sub = ro_bus.subscribe();
        execute_on_client(
            &ro_client,
            &ro_profile,
            "SELECT number FROM system.numbers LIMIT 5",
            &ro_bus,
            None,
        )
        .await
        .unwrap();
        execute_batch_on_client(&client, &format!("DROP USER IF EXISTS {ro_user}"))
            .await
            .unwrap();
    }
}

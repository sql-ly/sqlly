//! The HTTP side of the BigQuery driver: one [`Api`] per connection, with
//! retries, a single token refresh, and server-side cancel.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::Value;
use sqlly_core::{
    AuthenticationType, BigQuerySettings, ConnectionProfile, DatabaseType, DisplayMessage,
    EventBus, EventPayload, SessionId, StudioError, StudioResult, WarehouseSettings,
    is_warehouse_host,
};
use tokio_util::sync::CancellationToken;

use super::api::{ApiError, MAX_ATTEMPTS, backoff};
use super::job::Job;
use super::request::{self, ApiRequest, JobRef, Method, QuerySpec};

pub const DEFAULT_HOST: &str = "bigquery.googleapis.com";

/// Above the longest wait asked of the server for one call.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Pages are about 20 MB; a single row may reach 100 MB, more as JSON.
const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;

/// How long a cancel waits for the server to say the job stopped.
const CANCEL_DEADLINE: Duration = Duration::from_secs(5);
const CANCEL_POLL: Duration = Duration::from_millis(300);

const MAX_CACHED_HTTP_CLIENTS: usize = 16;

/// Supplies a fresh token after the server refused one. Implementations must
/// never open a browser: this runs in the background of a query.
#[async_trait]
pub trait TokenSource: Send + Sync {
    /// `rejected` is the token the server answered 401 to; a newer one that
    /// another caller already fetched may be returned at once.
    async fn refresh(&self, rejected: &str) -> StudioResult<String>;
}

/// Why a call has no usable answer.
#[derive(Debug)]
pub(super) enum CallError {
    Api(ApiError),
    /// No complete answer arrived; the server may have acted on the call.
    Lost(String),
    /// A complete answer that is not the documented JSON.
    Malformed(String),
    /// The token could not be refreshed.
    SignIn(StudioError),
    Cancelled,
}

impl CallError {
    /// For calls that only read.
    pub(super) fn into_studio(self) -> StudioError {
        match self {
            CallError::Api(error) => error.into_studio(),
            CallError::Lost(detail) => {
                StudioError::Connection(format!("cannot reach BigQuery: {detail}"))
            }
            CallError::Malformed(detail) => StudioError::QueryExecution(detail),
            CallError::SignIn(error) => error,
            CallError::Cancelled => StudioError::QueryCancelled,
        }
    }
}

#[derive(Clone)]
pub(super) struct Api {
    http: reqwest::Client,
    /// Ends with `/bigquery/v2/`.
    base_url: String,
    token: Arc<parking_lot::Mutex<String>>,
    source: Option<Arc<dyn TokenSource>>,
    /// Shortens every wait; only the loopback test server sets it.
    quick: bool,
}

impl Api {
    pub(super) fn pause(&self, wait: Duration) -> Duration {
        if self.quick { wait / 50 } else { wait }
    }

    /// Send `request`, retrying what may be sent again, until `cancel`.
    pub(super) async fn call(
        &self,
        request: &ApiRequest,
        cancel: &CancellationToken,
    ) -> Result<Value, CallError> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CallError::Cancelled),
            answer = self.call_with_retries(request) => answer,
        }
    }

    async fn call_with_retries(&self, request: &ApiRequest) -> Result<Value, CallError> {
        let mut refreshed = false;
        let mut attempt = 1;
        loop {
            let token = self.token.lock().clone();
            let error = match self.send(request, &token).await {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            let retry = match &error {
                CallError::Api(api) if api.is_unauthenticated() => {
                    if let Some(source) = self.source.as_ref().filter(|_| !refreshed) {
                        refreshed = true;
                        let fresh = source.refresh(&token).await.map_err(CallError::SignIn)?;
                        *self.token.lock() = fresh;
                        continue;
                    }
                    false
                }
                CallError::Api(api) => api.is_retryable(),
                CallError::Lost(_) => true,
                _ => false,
            };
            if !retry || attempt >= MAX_ATTEMPTS {
                return Err(error);
            }
            let jitter = f64::from(uuid::Uuid::new_v4().as_bytes()[0]) / 255.0;
            tokio::time::sleep(self.pause(backoff(attempt, jitter))).await;
            attempt += 1;
        }
    }

    async fn send(&self, request: &ApiRequest, token: &str) -> Result<Value, CallError> {
        let url = format!("{}{}", self.base_url, request.path);
        let builder = match request.method {
            Method::Get => self.http.get(url),
            Method::Post => self
                .http
                .post(url)
                .header("Content-Type", "application/json")
                .body(
                    request
                        .body
                        .as_ref()
                        .map_or_else(String::new, Value::to_string),
                ),
        };
        let response = builder
            .query(&request.query)
            .header("Accept", "application/json")
            .bearer_auth(token)
            .send()
            .await
            .map_err(lost)?;
        let status = response.status().as_u16();
        let body = read_body(response).await?;
        if !(200..300).contains(&status) {
            return Err(CallError::Api(ApiError::from_body(
                status,
                &String::from_utf8_lossy(&body),
            )));
        }
        serde_json::from_slice(&body).map_err(|e| {
            CallError::Malformed(format!("BigQuery sent an answer SQLLY cannot read: {e}"))
        })
    }

    /// Ask the server to stop `job` and wait briefly for it to say so.
    pub(super) async fn cancel_job(&self, job: &JobRef) -> CancelOutcome {
        let job_id = job.job_id.clone();
        let last_error = Arc::new(parking_lot::Mutex::new(None::<String>));
        let exchange = async {
            let mut accepted = false;
            loop {
                let request = if accepted {
                    request::get_job(job)
                } else {
                    request::cancel_job(job)
                };
                match self.call_with_retries(&request).await {
                    Ok(answer) => {
                        let state = if accepted {
                            Job(answer)
                        } else {
                            Job(answer["job"].clone())
                        };
                        accepted = true;
                        *last_error.lock() = None;
                        if state.is_done() {
                            let stopped = state.failure().is_some_and(|e| e.reason == "stopped");
                            return if stopped {
                                CancelOutcome::ServerConfirmed {
                                    job_id: job_id.clone(),
                                }
                            } else {
                                CancelOutcome::Finished {
                                    job_id: job_id.clone(),
                                }
                            };
                        }
                    }
                    // The submit may still be on its way, so "not found" is
                    // not final.
                    Err(CallError::Api(error)) if error.is_not_found() => {
                        *last_error.lock() = Some(error.message);
                    }
                    Err(error) => {
                        return CancelOutcome::ClientOnly {
                            job_id: job_id.clone(),
                            reason: error.into_studio().to_string(),
                        };
                    }
                }
                tokio::time::sleep(self.pause(CANCEL_POLL)).await;
            }
        };
        match tokio::time::timeout(CANCEL_DEADLINE, exchange).await {
            Ok(outcome) => outcome,
            Err(_) => match last_error.lock().take() {
                Some(reason) => CancelOutcome::ClientOnly {
                    job_id: job.job_id.clone(),
                    reason,
                },
                None => CancelOutcome::Requested {
                    job_id: job.job_id.clone(),
                },
            },
        }
    }
}

fn lost(error: reqwest::Error) -> CallError {
    // The URL names the project and job and adds nothing for the reader.
    let error = error.without_url();
    let mut detail = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(inner) = source {
        detail = format!("{detail}: {inner}");
        source = inner.source();
    }
    CallError::Lost(detail)
}

async fn read_body(response: reqwest::Response) -> Result<Vec<u8>, CallError> {
    let stream = response.bytes_stream();
    tokio::pin!(stream);
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(lost)?;
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(CallError::Malformed(format!(
                "BigQuery's answer is larger than SQLLY reads in one piece ({} MB)",
                MAX_BODY_BYTES / (1024 * 1024)
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// What the driver is running right now, for Cancel.
#[derive(Debug, Clone)]
pub(super) struct Running {
    pub(super) job: JobRef,
    pub(super) session_id: Option<SessionId>,
}

/// A BigQuery "connection": an HTTP client, a token and the profile's job
/// settings. Nothing is held open or polled between requests.
pub struct BigQueryClient {
    pub(super) api: Api,
    pub(super) spec: QuerySpec,
    pub(super) account_scope: String,
    pub(super) extra_projects: Vec<String>,
    pub(super) use_session: bool,
    pub(super) session_id: Arc<parking_lot::Mutex<Option<String>>>,
    pub(super) running: Arc<parking_lot::Mutex<Option<Running>>>,
    pub(super) cancel: CancellationToken,
}

impl BigQueryClient {
    /// The project the explorer shows and unqualified datasets belong to.
    pub fn data_project(&self) -> &str {
        &self.spec.data_project
    }

    /// The project that runs, and pays for, the jobs.
    pub fn billing_project(&self) -> &str {
        &self.spec.billing_project
    }

    /// The active BigQuery session id for this client, when `use_session` is
    /// enabled and a session has been created.
    pub fn session_id(&self) -> Option<String> {
        self.session_id.lock().clone()
    }

    /// Update or clear the active BigQuery session id.
    pub fn set_session_id(&self, id: Option<String>) {
        *self.session_id.lock() = id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    }

    /// Stable per-connection namespace (server + account/project) used to scope
    /// catalog invalidation so DDL on one connection never evicts another.
    pub(super) fn cache_namespace(&self) -> String {
        format!("{}\n{}", self.api.base_url, self.account_scope)
    }

    /// What a cached answer for `request` belongs to: the server, the stable
    /// account/project identity, the path, and all query parameters.
    pub(super) fn cache_scope(&self, request: &ApiRequest) -> String {
        let mut scope = format!("{}\n{}", self.cache_namespace(), request.path);
        for (name, value) in &request.query {
            scope.push('\n');
            scope.push_str(name);
            scope.push('=');
            scope.push_str(value);
        }
        scope
    }

    /// A free read (list or get) with cancel.
    pub(super) async fn read(&self, request: &ApiRequest) -> StudioResult<Value> {
        self.api
            .call(request, &self.cancel)
            .await
            .map_err(CallError::into_studio)
    }
}

/// Open a client with the token on the profile. Nothing is sent yet.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<BigQueryClient> {
    open_client_with(profile, None).await
}

/// [`open_client`] with a source of fresh tokens, so a run that outlives its
/// token goes on.
pub async fn open_client_with(
    profile: &ConnectionProfile,
    source: Option<Arc<dyn TokenSource>>,
) -> StudioResult<BigQueryClient> {
    let host = match profile.server.trim() {
        "" => DEFAULT_HOST,
        host => host,
    };
    if !is_warehouse_host(DatabaseType::BigQuery, host) {
        return Err(StudioError::InvalidProfileMessage(
            DisplayMessage::new(
                "services.errors.bigquery_host",
                format!(
                    "{host} is not the BigQuery API. SQLLY sends a Google sign-in only to {DEFAULT_HOST}."
                ),
            )
            .with_arg("host", host)
            .with_arg("expected", DEFAULT_HOST),
        ));
    }
    let ready = sqlly_core::external_secret::ready(profile).await?;
    let profile = ready.as_ref();
    let http = http_client(profile)?;
    let base_url = format!("https://{}/bigquery/v2/", host.to_ascii_lowercase());
    build_client(profile, http, base_url, source, false)
}

/// A client for a scripted server on 127.0.0.1, for tests. Refuses any other
/// address, so it cannot be used to send a token elsewhere.
#[doc(hidden)]
pub fn open_loopback_client(
    profile: &ConnectionProfile,
    port: u16,
    source: Option<Arc<dyn TokenSource>>,
) -> StudioResult<BigQueryClient> {
    let tls = crate::pg::rustls_config(profile, sqlly_core::TlsMode::VerifyFull)?;
    let http = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| StudioError::Connection(format!("cannot build the HTTP client: {e}")))?;
    let base_url = format!("http://127.0.0.1:{port}/bigquery/v2/");
    build_client(profile, http, base_url, source, true)
}

fn build_client(
    profile: &ConnectionProfile,
    http: reqwest::Client,
    base_url: String,
    source: Option<Arc<dyn TokenSource>>,
    quick: bool,
) -> StudioResult<BigQueryClient> {
    let settings = match &profile.warehouse {
        Some(WarehouseSettings::BigQuery(settings)) => settings.clone(),
        _ => BigQuerySettings::default(),
    };
    let set = |text: Option<&str>| {
        text.map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    let billing_project = settings.billing_project.trim().to_string();
    let data_project = set(profile.database.as_deref()).unwrap_or_else(|| billing_project.clone());
    let account_scope = stable_account_scope(profile, &billing_project, &data_project);
    Ok(BigQueryClient {
        api: Api {
            http,
            base_url,
            token: Arc::new(parking_lot::Mutex::new(token(profile)?)),
            source,
            quick,
        },
        spec: QuerySpec {
            billing_project,
            data_project,
            default_dataset: set(settings.default_dataset.as_deref()),
            location: set(settings.location.as_deref()),
            maximum_bytes_billed: settings.maximum_bytes_billed,
            timeout: profile.statement_timeout(),
            use_query_cache: settings.use_query_cache,
            labels: settings.labels,
            create_session: false,
            session_id: None,
        },
        account_scope,
        extra_projects: settings
            .extra_projects
            .iter()
            .filter_map(|project| set(Some(project)))
            .collect(),
        use_session: settings.use_session,
        session_id: Arc::new(parking_lot::Mutex::new(None)),
        running: Arc::new(parking_lot::Mutex::new(None)),
        cancel: CancellationToken::new(),
    })
}

/// Stable cache identity for a profile: never hashes the short-lived bearer
/// token so hourly token refreshes do not bust the catalog cache, while still
/// isolating different connections, service accounts, impersonations and
/// projects.
fn stable_account_scope(
    profile: &ConnectionProfile,
    billing_project: &str,
    data_project: &str,
) -> String {
    let auth_identity = match &profile.authentication {
        AuthenticationType::Warehouse(auth) => match auth {
            sqlly_core::WarehouseAuth::GoogleDefault { impersonate } => {
                format!("google-default:{}", impersonate.as_deref().unwrap_or(""))
            }
            sqlly_core::WarehouseAuth::GoogleServiceAccountFile { path, impersonate } => {
                format!(
                    "google-sa:{}:{}",
                    path.display(),
                    impersonate.as_deref().unwrap_or("")
                )
            }
            sqlly_core::WarehouseAuth::BrowserOAuth {
                client_id,
                impersonate,
                ..
            } => {
                format!(
                    "browser:{client_id}:{}:{:?}",
                    impersonate.as_deref().unwrap_or(""),
                    profile.id
                )
            }
            other => format!("{}:{:?}", other.method(), profile.id),
        },
        _ => format!("profile:{:?}", profile.id),
    };
    format!("{auth_identity}\n{billing_project}\n{data_project}")
}

fn token(profile: &ConnectionProfile) -> StudioResult<String> {
    let token = match (&profile.runtime_cloud_iam_token, &profile.authentication) {
        (Some(token), _) => token.trim().to_string(),
        (None, AuthenticationType::AuthToken { secret_ref }) => {
            secret_ref.resolve()?.trim().to_string()
        }
        _ => String::new(),
    };
    if token.is_empty() {
        return Err(StudioError::AuthenticationMessage(DisplayMessage::new(
            "services.errors.bigquery_not_signed_in",
            "This connection has no Google sign-in yet. Open the connection, choose how to sign in, and connect again.",
        )));
    }
    Ok(token)
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct HttpClientKey {
    connect_timeout: Duration,
    ca_file: Option<std::path::PathBuf>,
    /// So an edited CA file is read again.
    ca_modified: Option<std::time::SystemTime>,
}

/// The shared connection pool for the profile's network settings. Tokens are
/// never part of it: each request carries its own.
fn http_client(profile: &ConnectionProfile) -> StudioResult<reqwest::Client> {
    static CLIENTS: std::sync::OnceLock<
        parking_lot::Mutex<HashMap<HttpClientKey, reqwest::Client>>,
    > = std::sync::OnceLock::new();
    let clients = CLIENTS.get_or_init(Default::default);
    let key = HttpClientKey {
        connect_timeout: profile.timeout(),
        ca_modified: profile
            .tls_ca_file
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok()),
        ca_file: profile.tls_ca_file.clone(),
    };
    if let Some(client) = clients.lock().get(&key) {
        return Ok(client.clone());
    }
    let tls = crate::pg::rustls_config(profile, sqlly_core::TlsMode::VerifyFull)?;
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .connect_timeout(key.connect_timeout)
        .read_timeout(READ_IDLE_TIMEOUT)
        // Following a redirect would send the token to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| StudioError::Connection(format!("cannot build the HTTP client: {e}")))?;
    let mut clients = clients.lock();
    if clients.len() >= MAX_CACHED_HTTP_CLIENTS {
        clients.clear();
    }
    clients.insert(key, client.clone());
    Ok(client)
}

/// What a cancel request achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    /// No job was running.
    Idle,
    /// The job is stopped.
    ServerConfirmed { job_id: String },
    /// The server accepted the request; the job had not stopped yet.
    Requested { job_id: String },
    /// The job ended before the request reached it.
    Finished { job_id: String },
    /// The server did not accept the request.
    ClientOnly { job_id: String, reason: String },
}

impl CancelOutcome {
    /// The Messages-tab text for the outcome.
    pub fn message(&self) -> Option<String> {
        match self {
            CancelOutcome::Idle => None,
            CancelOutcome::ServerConfirmed { job_id } => Some(format!(
                "Cancelled: BigQuery stopped job {job_id}. Google may still bill for the work it had done."
            )),
            CancelOutcome::Requested { job_id } => Some(format!(
                "Cancel requested: BigQuery accepted it for job {job_id}, which had not stopped yet. Google may still bill for the work it does."
            )),
            CancelOutcome::Finished { job_id } => Some(format!(
                "Stopped reading: job {job_id} had already finished when the cancel reached BigQuery."
            )),
            CancelOutcome::ClientOnly { job_id, reason } => Some(format!(
                "Stopped: SQLLY stopped waiting, but BigQuery did not accept the cancel for job {job_id}, so it may still finish and be billed ({reason})."
            )),
        }
    }
}

/// Server-side cancellation handle for a [`BigQueryClient`].
#[derive(Clone)]
pub struct BigQueryCancelHandle {
    api: Api,
    running: Arc<parking_lot::Mutex<Option<Running>>>,
    cancel: CancellationToken,
}

impl BigQueryCancelHandle {
    /// The session the running job streams into, for the cancel message.
    pub fn running_session(&self) -> Option<SessionId> {
        self.running.lock().as_ref()?.session_id.clone()
    }

    /// Cancel: the running job is captured and the driver loop released at
    /// once; the returned future stops the job on the server and must be
    /// awaited.
    pub fn cancel(self) -> impl std::future::Future<Output = CancelOutcome> + Send + 'static {
        let running = self.running.lock().clone();
        self.cancel.cancel();
        async move {
            match running {
                Some(running) => self.api.cancel_job(&running.job).await,
                None => CancelOutcome::Idle,
            }
        }
    }
}

/// Obtain a cancellation handle for the client.
pub fn cancel_handle(client: &BigQueryClient) -> BigQueryCancelHandle {
    BigQueryCancelHandle {
        api: client.api.clone(),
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

/// Marks a job as running and stops it on the server if the run ends without
/// knowing how the job did: a dropped future, a lost connection, an error.
pub(super) struct JobGuard<'a> {
    client: &'a BigQueryClient,
    job: JobRef,
    armed: bool,
}

impl<'a> JobGuard<'a> {
    pub(super) fn new(
        client: &'a BigQueryClient,
        job: JobRef,
        session_id: Option<SessionId>,
    ) -> Self {
        *client.running.lock() = Some(Running {
            job: job.clone(),
            session_id,
        });
        Self {
            client,
            job,
            armed: true,
        }
    }

    pub(super) fn job(&self) -> &JobRef {
        &self.job
    }

    /// Take the reference the server gave, which adds the location.
    pub(super) fn update(&mut self, job: JobRef) {
        if let Some(running) = self.client.running.lock().as_mut() {
            running.job = job.clone();
        }
        self.job = job;
    }

    /// The job has ended, or never existed.
    pub(super) fn settle(&mut self) {
        self.armed = false;
    }
}

impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        *self.client.running.lock() = None;
        // After Cancel, the cancel handle stops the job and reports on it.
        if !self.armed || self.client.cancel.is_cancelled() {
            return;
        }
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let api = self.client.api.clone();
            let job = self.job.clone();
            runtime.spawn(async move {
                let outcome = api.cancel_job(&job).await;
                tracing::info!(job = %job.job_id, ?outcome, "stopped an abandoned BigQuery job");
            });
        }
    }
}

/// Sleep that ends early on Cancel.
pub(super) async fn pause(client: &BigQueryClient, wait: Duration) -> StudioResult<()> {
    tokio::select! {
        biased;
        _ = client.cancel.cancelled() => Err(StudioError::QueryCancelled),
        _ = tokio::time::sleep(client.api.pause(wait)) => Ok(()),
    }
}

pub(super) fn millis_since(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

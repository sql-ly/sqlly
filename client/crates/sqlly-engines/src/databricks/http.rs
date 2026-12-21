//! Sending requests: the signed-in API client, and the separate client that
//! downloads result files.
//!
//! The two are kept apart on purpose. A result link is a credential for a
//! storage account outside the workspace, so the bearer token must not go
//! there, and neither the link nor an error naming it may be logged or shown.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::Value;
use sqlly_core::{
    ConnectionProfile, DatabaseType, DisplayMessage, StudioError, StudioResult,
    warehouse::is_warehouse_host,
};

use super::api::{ApiError, Malformed, retry_delay};

/// Mints a new bearer token after the server refused the current one. It must
/// not open a browser: the driver calls it in the middle of a run.
pub type TokenRefresher = Arc<dyn Fn() -> BoxFuture<'static, StudioResult<String>> + Send + Sync>;

/// How long a connection may deliver nothing before it counts as dead. Every
/// API call answers at once, because none waits for a statement to finish.
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Largest API reply read. An inline result is at most 25 MiB by the server's
/// count, which can be larger as JSON.
const MAX_REPLY_BYTES: usize = 256 * 1024 * 1024;

/// Largest result file read. Chunks are far smaller in practice; the cap only
/// keeps a wrong reply from exhausting memory.
const MAX_DOWNLOAD_BYTES: usize = 1024 * 1024 * 1024;

const MAX_ERROR_BYTES: usize = 64 * 1024;

/// Times a request that changes nothing is repeated.
const READ_RETRIES: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verb {
    Get,
    Post,
}

/// Why a call produced no usable reply.
#[derive(Debug)]
pub(super) enum CallError {
    /// The connection was never made, so the server saw nothing.
    NotSent(String),
    /// The request may have arrived, but its reply did not.
    Lost(String),
    Refused(ApiError),
    /// The reply arrived but cannot be used.
    Unusable(String),
    /// SQLLY could not make the call: a setting is missing, or the sign-in
    /// could not be renewed.
    Local(StudioError),
}

impl CallError {
    fn is_transient(&self) -> bool {
        match self {
            CallError::NotSent(_) | CallError::Lost(_) => true,
            CallError::Refused(error) => error.is_transient(),
            CallError::Unusable(_) | CallError::Local(_) => false,
        }
    }

    pub(super) fn is_not_found(&self) -> bool {
        matches!(self, CallError::Refused(error) if error.status == 404)
    }

    pub(super) fn detail(&self) -> String {
        match self {
            CallError::NotSent(text) | CallError::Lost(text) | CallError::Unusable(text) => {
                text.clone()
            }
            CallError::Refused(error) => error.describe(),
            CallError::Local(error) => error.to_string(),
        }
    }

    /// As the error of a run. Never [`StudioError::Connection`]: the query
    /// path takes that as leave to run the whole script again.
    pub(super) fn into_studio(self) -> StudioError {
        match self {
            CallError::NotSent(text) | CallError::Lost(text) | CallError::Unusable(text) => {
                StudioError::QueryExecution(text)
            }
            CallError::Refused(error) if error.status == 401 => {
                StudioError::AuthenticationMessage(
                    DisplayMessage::new(
                        "services.databricks.errors.sign_in_refused",
                        format!(
                            "Databricks did not accept the sign-in. The token may have expired or been revoked: sign in again, or paste a new token. {}",
                            error.describe()
                        ),
                    )
                    .with_arg("detail", error.describe()),
                )
            }
            CallError::Refused(error) if error.status == 403 => {
                StudioError::PermissionDenied(error.describe())
            }
            CallError::Refused(error) => StudioError::QueryExecution(error.describe()),
            CallError::Local(error) => error,
        }
    }
}

impl From<Malformed> for StudioError {
    fn from(error: Malformed) -> Self {
        StudioError::QueryExecution(error.0)
    }
}

/// The workspace address a profile names: a bare host, or a pasted `https`
/// URL whose path is ignored.
pub(super) fn workspace_host(server: &str) -> StudioResult<String> {
    let server = server.trim();
    let host = server
        .strip_prefix("https://")
        .unwrap_or(server)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_warehouse_host(DatabaseType::Databricks, &host) {
        return Ok(host);
    }
    Err(StudioError::InvalidProfileMessage(
        DisplayMessage::new(
            "services.databricks.errors.not_a_workspace",
            format!(
                "\"{server}\" is not a Databricks workspace address. Use the host from your browser, such as adb-1234567890123456.7.azuredatabricks.net or dbc-a1b2c3d4.cloud.databricks.com."
            ),
        )
        .with_arg("server", server),
    ))
}

/// The signed-in client for one workspace. Cloning shares the connections and
/// the token, so a refresh is seen by every clone.
#[derive(Clone)]
pub(super) struct Api {
    http: reqwest::Client,
    downloads: reqwest::Client,
    base_url: String,
    token: Arc<parking_lot::Mutex<String>>,
    refresher: Option<TokenRefresher>,
    /// Set only by the tests' constructor, whose server is on this machine.
    loopback: bool,
}

impl Api {
    pub(super) fn new(
        profile: &ConnectionProfile,
        base_url: String,
        token: String,
        loopback: bool,
    ) -> StudioResult<Self> {
        let build = || -> StudioResult<reqwest::Client> {
            // reqwest is built without a crypto provider of its own: hand it
            // the same ring-backed config the other HTTP drivers use, always
            // verifying the certificate.
            let tls = crate::pg::rustls_config(profile, sqlly_core::TlsMode::VerifyFull)?;
            let mut builder = reqwest::Client::builder()
                .tls_backend_preconfigured(tls)
                .user_agent(concat!("SQLLY/", env!("CARGO_PKG_VERSION")))
                .connect_timeout(profile.timeout())
                .read_timeout(READ_IDLE_TIMEOUT)
                // Following one would hand the request to another host.
                .redirect(reqwest::redirect::Policy::none());
            if loopback {
                builder = builder.no_proxy();
            }
            builder
                .build()
                .map_err(|e| StudioError::Connection(format!("cannot build the HTTP client: {e}")))
        };
        Ok(Self {
            http: build()?,
            downloads: build()?,
            base_url,
            token: Arc::new(parking_lot::Mutex::new(token)),
            refresher: None,
            loopback,
        })
    }

    pub(super) fn set_refresher(&mut self, refresher: TokenRefresher) {
        self.refresher = Some(refresher);
    }

    pub(super) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(super) fn token(&self) -> String {
        self.token.lock().clone()
    }

    async fn send_once(
        &self,
        verb: Verb,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        token: &str,
    ) -> Result<Bytes, CallError> {
        let url = format!("{}{path}", self.base_url);
        let mut request = match verb {
            Verb::Get => self.http.get(url),
            Verb::Post => self.http.post(url),
        }
        .bearer_auth(token)
        .header("Accept", "application/json");
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let host = self.base_url.trim_start_matches("https://");
        let response = request.send().await.map_err(|e| {
            let never_connected = e.is_connect();
            let text = format!("cannot reach {host}: {}", describe(e));
            if never_connected {
                CallError::NotSent(text)
            } else {
                CallError::Lost(text)
            }
        })?;
        read_reply(response, MAX_REPLY_BYTES).await
    }

    /// One call. A refused token is renewed and the call repeated once, which
    /// is safe for any request: a 401 means the server did nothing with it.
    pub(super) async fn call(
        &self,
        verb: Verb,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Bytes, CallError> {
        let token = self.token();
        let first = self.send_once(verb, path, query, body, &token).await;
        let (Err(CallError::Refused(refused)), Some(refresher)) = (&first, &self.refresher) else {
            return first;
        };
        if refused.status != 401 {
            return first;
        }
        // Another call may have renewed it while this one was under way.
        let current = self.token();
        let renewed = if current == token {
            let renewed = refresher().await.map_err(CallError::Local)?;
            *self.token.lock() = renewed.clone();
            renewed
        } else {
            current
        };
        self.send_once(verb, path, query, body, &renewed).await
    }

    /// A read, repeated while the failure looks temporary.
    pub(super) async fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<Bytes, CallError> {
        let mut attempt = 0;
        loop {
            let error = match self.call(Verb::Get, path, query, None).await {
                Ok(reply) => return Ok(reply),
                Err(error) => error,
            };
            if attempt >= READ_RETRIES || !error.is_transient() {
                return Err(error);
            }
            let wanted = match &error {
                CallError::Refused(refused) => refused.retry_after,
                _ => None,
            };
            tokio::time::sleep(retry_delay(attempt, wanted)).await;
            attempt += 1;
        }
    }

    /// A result file from its presigned address, without any credential of
    /// ours.
    pub(super) async fn download(&self, address: &str) -> Result<Bytes, CallError> {
        if !is_safe_download(address, self.loopback) {
            return Err(CallError::Unusable(
                "the server gave a result address that is not https, so SQLLY did not open it"
                    .to_string(),
            ));
        }
        let response =
            self.downloads.get(address).send().await.map_err(|e| {
                CallError::Lost(format!("the result download failed: {}", describe(e)))
            })?;
        read_reply(response, MAX_DOWNLOAD_BYTES).await
    }
}

/// Whether a presigned address may be opened: `https`, with no user
/// information, except for a test server on this machine.
fn is_safe_download(address: &str, loopback: bool) -> bool {
    let Ok(url) = url::Url::parse(address) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    match url.scheme() {
        "https" => url.host_str().is_some(),
        "http" => loopback && matches!(url.host_str(), Some("127.0.0.1" | "localhost")),
        _ => false,
    }
}

/// `error`'s text without the address, which may be a presigned one.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut text = error.to_string();
    // reqwest keeps the useful part ("connection refused") in the source.
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

async fn read_reply(response: reqwest::Response, limit: usize) -> Result<Bytes, CallError> {
    let status = response.status();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let limit = if status.is_success() {
        limit
    } else {
        MAX_ERROR_BYTES
    };
    let mut stream = response.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    while let Some(piece) = stream.next().await {
        let piece = match piece {
            Ok(piece) => piece,
            // The status already names the failure.
            Err(_) if !status.is_success() => break,
            Err(e) => {
                return Err(CallError::Lost(format!(
                    "the reply ended before it was complete: {}",
                    describe(e)
                )));
            }
        };
        if body.len() + piece.len() > limit {
            if !status.is_success() {
                break;
            }
            return Err(CallError::Unusable(format!(
                "the reply is larger than SQLLY reads in one piece ({} MB)",
                limit / (1024 * 1024)
            )));
        }
        body.extend_from_slice(&piece);
    }
    if status.is_success() {
        Ok(Bytes::from(body))
    } else {
        Err(CallError::Refused(ApiError::parse(
            status.as_u16(),
            retry_after.as_deref(),
            &body,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_workspace_hosts_are_accepted() {
        for (server, host) in [
            ("adb-1.2.azuredatabricks.net", "adb-1.2.azuredatabricks.net"),
            (
                " https://DBC-1.cloud.databricks.com/sql/editor?o=1 ",
                "dbc-1.cloud.databricks.com",
            ),
        ] {
            assert_eq!(workspace_host(server).unwrap(), host);
        }
        for server in [
            "",
            "http://dbc-1.cloud.databricks.com",
            "evil.test",
            "evil.test/dbc-1.cloud.databricks.com",
            "dbc-1.cloud.databricks.com:8443",
            "user@dbc-1.cloud.databricks.com",
            "127.0.0.1",
            "localhost",
        ] {
            assert!(workspace_host(server).is_err(), "{server}");
        }
    }

    #[test]
    fn result_addresses_must_be_https() {
        assert!(is_safe_download(
            "https://b.s3.amazonaws.com/x?sig=1",
            false
        ));
        for address in [
            "http://b.s3.amazonaws.com/x",
            "http://127.0.0.1/x",
            "file:///etc/passwd",
            "https://user:pw@b.test/x",
            "nonsense",
        ] {
            assert!(!is_safe_download(address, false), "{address}");
        }
        assert!(is_safe_download("http://127.0.0.1:9/x", true));
        assert!(!is_safe_download("http://b.test/x", true));
    }
}

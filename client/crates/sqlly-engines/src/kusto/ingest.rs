//! Sending data to a cluster: one request straight to the engine
//! (streaming), or a file handed to the ingestion service (queued).
//!
//! Each send answers with one of three things, never two at once: accepted,
//! refused, or no answer. A request that got no answer is not sent again,
//! because that could load the same rows twice.
//!
//! <https://learn.microsoft.com/kusto/api/rest/streaming-ingest>,
//! <https://learn.microsoft.com/kusto/api/netfx/kusto-ingest-client-rest>

use std::time::Duration;

use sqlly_core::{ConnectionProfile, KustoEndpoint, MaterializedResultSet, StudioError};
use tokio_util::sync::CancellationToken;

use super::{
    KustoClient, access_token, error_body, http_client, new_request_id, open_client,
    query_rows_on_client, response_error,
};

/// Long enough for a 100 MB file on a slow line; a send is never retried.
const SEND_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// The storage protocol version sent; any later service accepts it.
const STORAGE_VERSION: &str = "2019-12-12";
/// The most a failure queue's answer may hold.
const MAX_PEEK_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Nothing of this request is in the table.
    Refused(String),
    /// The request may have worked: its answer never came.
    NoAnswer(String),
}

impl SendError {
    fn of(error: reqwest::Error) -> Self {
        // The address may hold a signature.
        let error = error.without_url();
        if error.is_connect() || error.is_builder() {
            Self::Refused(error.to_string())
        } else {
            Self::NoAnswer(error.to_string())
        }
    }

    fn of_studio(error: StudioError) -> Self {
        Self::Refused(error.to_string())
    }
}

/// The status of an answer that is not a success. The service refuses with a
/// 4xx; with anything else it may have failed after the data was stored.
fn status_error(status: u16, message: String) -> SendError {
    if (400..500).contains(&status) && status != 408 {
        SendError::Refused(message)
    } else {
        SendError::NoAnswer(message)
    }
}

/// Whether the connection may change data, judged by the same policy as any
/// command: loading is one, however the bytes travel.
fn check_policy(profile: &ConnectionProfile) -> Result<(), SendError> {
    sqlly_intel::query::safety::apply_connection_policy_for(
        profile,
        ".ingest inline into table ['T'] <| 1",
    )
    .map(|_| ())
    .map_err(SendError::of_studio)
}

/// Load one CSV chunk through the engine's streaming endpoint. The columns
/// are the table's, in its order.
pub async fn stream_csv(
    profile: &ConnectionProfile,
    table: &str,
    csv: Vec<u8>,
    cancel: &CancellationToken,
) -> Result<(), SendError> {
    check_policy(profile)?;
    let client = open_client(profile).await.map_err(SendError::of_studio)?;
    if client.endpoint.monitor.is_some() {
        return Err(SendError::Refused(
            "Azure Monitor data cannot be loaded through this address".to_string(),
        ));
    }
    let mut url = reqwest::Url::parse(&client.endpoint.base_url)
        .map_err(|e| SendError::Refused(e.to_string()))?;
    url.path_segments_mut()
        .map_err(|()| SendError::Refused("not a cluster address".to_string()))?
        .pop_if_empty()
        .extend(["v1", "rest", "ingest", client.database(), table]);
    url.query_pairs_mut().append_pair("streamFormat", "Csv");
    let mut request = client
        .http
        .post(url)
        .timeout(SEND_TIMEOUT)
        .header("Accept", "application/json")
        .header("Content-Type", "application/octet-stream")
        .header("x-ms-client-request-id", new_request_id("Ingest"))
        .header("x-ms-app", "SQLLY")
        .body(csv);
    if let Some(token) = client.token.as_deref()
        && client.endpoint.accepts_token()
    {
        request = request.bearer_auth(token);
    }
    let response = send(request, cancel).await?;
    let status = response.status().as_u16();
    if response.status().is_success() {
        return Ok(());
    }
    let message = response_error(status, &error_body(response).await).to_string();
    Err(status_error(status, message))
}

async fn send(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, SendError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SendError::NoAnswer("stopped".to_string())),
        response = super::send_retrying_connect(request) => response.map_err(SendError::of),
    }
}

/// The ingestion service of a cluster: `ingest-<host>`.
pub struct IngestService {
    client: KustoClient,
}

impl IngestService {
    /// The token is the cluster's own; the address passes the same check as
    /// any cluster address before the token can go to it.
    pub fn open(profile: &ConnectionProfile) -> Result<Self, SendError> {
        check_policy(profile)?;
        let cluster =
            KustoEndpoint::parse(&profile.server).map_err(|e| SendError::Refused(e.to_string()))?;
        if cluster.local {
            return Err(SendError::Refused(
                "a local emulator has no ingestion service".to_string(),
            ));
        }
        let token = access_token(profile, &cluster).map_err(SendError::of_studio)?;
        let endpoint = KustoEndpoint::parse(&ingest_address(&cluster.base_url))
            .map_err(|e| SendError::Refused(e.to_string()))?;
        let http = http_client(profile, &endpoint).map_err(SendError::of_studio)?;
        Ok(Self {
            client: KustoClient {
                http,
                endpoint,
                database: None,
                token,
                server_timeout: None,
                read_only: false,
                select_only: false,
                running: Default::default(),
                cancel: CancellationToken::new(),
            },
        })
    }

    pub fn address(&self) -> &str {
        self.client.base_url()
    }

    /// The storage the service lends for uploads, as
    /// `ResourceTypeName`, `StorageRoot`. The addresses are signed: never
    /// show or keep them.
    pub async fn resources(&self) -> Result<MaterializedResultSet, SendError> {
        self.ask(".get ingestion resources").await
    }

    /// The token each queued message carries, in `AuthorizationContext`.
    pub async fn identity(&self) -> Result<MaterializedResultSet, SendError> {
        self.ask(".get kusto identity token").await
    }

    async fn ask(&self, command: &str) -> Result<MaterializedResultSet, SendError> {
        query_rows_on_client(&self.client, command)
            .await
            .map_err(SendError::of_studio)
    }

    /// Put `bytes` at a signed blob address. No cluster token goes along.
    pub async fn upload(
        &self,
        signed_url: &str,
        bytes: Vec<u8>,
        cancel: &CancellationToken,
    ) -> Result<(), SendError> {
        let request = self
            .client
            .http
            .put(storage_url(signed_url)?)
            .timeout(SEND_TIMEOUT)
            .header("x-ms-blob-type", "BlockBlob")
            .header("x-ms-version", STORAGE_VERSION)
            .header("Content-Type", "application/octet-stream")
            .body(bytes);
        // An upload that failed loads nothing until it is queued.
        match self.storage(request, cancel).await {
            Ok(_) => Ok(()),
            Err(SendError::Refused(reason) | SendError::NoAnswer(reason)) => {
                Err(SendError::Refused(reason))
            }
        }
    }

    /// Post a queue message; from here on the service loads the file.
    pub async fn enqueue(
        &self,
        signed_messages_url: &str,
        body: String,
        cancel: &CancellationToken,
    ) -> Result<(), SendError> {
        let request = self
            .client
            .http
            .post(storage_url(signed_messages_url)?)
            .timeout(Duration::from_secs(120))
            .header("x-ms-version", STORAGE_VERSION)
            .header("Content-Type", "application/xml")
            .body(body);
        self.storage(request, cancel).await.map(|_| ())
    }

    /// Look at a queue without taking messages off it.
    pub async fn peek(
        &self,
        signed_messages_url: &str,
        cancel: &CancellationToken,
    ) -> Result<String, SendError> {
        let mut url = storage_url(signed_messages_url)?;
        url.query_pairs_mut()
            .append_pair("peekonly", "true")
            .append_pair("numofmessages", "32");
        let request = self
            .client
            .http
            .get(url)
            .timeout(Duration::from_secs(60))
            .header("x-ms-version", STORAGE_VERSION);
        let response = self.storage(request, cancel).await?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PEEK_BYTES as u64)
        {
            return Err(SendError::Refused("the answer is too large".to_string()));
        }
        response.text().await.map_err(SendError::of)
    }

    async fn storage(
        &self,
        request: reqwest::RequestBuilder,
        cancel: &CancellationToken,
    ) -> Result<reqwest::Response, SendError> {
        let response = send(request, cancel).await?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        // The body can quote the string that was signed; the code is enough.
        let code = response
            .headers()
            .get("x-ms-error-code")
            .and_then(|code| code.to_str().ok())
            .unwrap_or("no error code")
            .to_string();
        Err(status_error(status, format!("HTTP {status}, {code}")))
    }
}

fn ingest_address(base_url: &str) -> String {
    match base_url.strip_prefix("https://") {
        Some(host) if !host.starts_with("ingest-") => format!("https://ingest-{host}"),
        _ => base_url.to_string(),
    }
}

fn storage_url(url: &str) -> Result<reqwest::Url, SendError> {
    reqwest::Url::parse(url)
        .ok()
        .filter(|url| url.scheme() == "https" && url.host_str().is_some())
        .ok_or_else(|| SendError::Refused("not a storage address".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_client_error_is_a_refusal() {
        let of = |status| status_error(status, String::new());
        for status in [400, 401, 403, 404, 413, 429] {
            assert!(matches!(of(status), SendError::Refused(_)), "{status}");
        }
        for status in [302, 408, 500, 503, 504] {
            assert!(matches!(of(status), SendError::NoAnswer(_)), "{status}");
        }
    }

    #[test]
    fn the_ingest_address_is_derived_and_storage_must_be_https() {
        assert_eq!(
            ingest_address("https://c.westus.kusto.windows.net"),
            "https://ingest-c.westus.kusto.windows.net"
        );
        assert_eq!(
            ingest_address("https://ingest-c.kusto.windows.net"),
            "https://ingest-c.kusto.windows.net"
        );
        assert!(storage_url("https://a.blob.core.windows.net/c/f?sig=1").is_ok());
        assert!(storage_url("http://a.blob.core.windows.net/c/f?sig=1").is_err());
        assert_eq!(
            storage_url("nonsense?sig=SECRET"),
            Err(SendError::Refused("not a storage address".into()))
        );
    }

    #[test]
    fn a_read_only_connection_sends_nothing() {
        let mut profile =
            super::super::profile_for("t", "https://help.kusto.windows.net", None, None);
        assert!(check_policy(&profile).is_ok());
        profile.enforce_read_only = true;
        assert!(matches!(check_policy(&profile), Err(SendError::Refused(_))));
        assert!(IngestService::open(&profile).is_err());
    }
}

//! The shared query library of a SQLly team server, for the desktop app and
//! the command line.
//!
//! The server decides who may read and change what; this only asks. It signs
//! in with a library key the person made on the server's own pages. The
//! address is kept in a file and the key in the OS credential store.

use std::path::PathBuf;
use std::time::Duration;

use reqwest::{Method, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlly_ai::outbound::{Client, Feature, error_text, is_blocked};

const KEYRING_SERVICE: &str = "SQLLY.team-library";
/// The library holds up to 16 MiB of text, doubled by escapes.
const MAX_REPLY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum TeamError {
    #[error("no team server is connected")]
    NotConnected,
    /// Not an address a key may be sent to.
    #[error("the address must start with https://")]
    Address,
    #[error("the team server could not be reached: {0}")]
    Unreachable(String),
    /// Something answered, but not a SQLly team server: often a sign-in
    /// proxy in front of it.
    #[error("the address did not answer like a SQLly team server (status {0})")]
    NotTeamServer(u16),
    /// The server's own code.
    #[error("the team server refused: {0}")]
    Refused(String),
    /// Someone saved first; this is the query as it is now.
    #[error("someone else changed this query first")]
    Changed(Box<TeamQuery>),
    #[error("the connection to the team server could not be kept: {0}")]
    Store(String),
}

/// People and groups, by the names the company sign-in uses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct People {
    pub users: Vec<String>,
    pub groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct VersionInfo {
    pub revision: u64,
    pub name: String,
    pub by: String,
    pub at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamQuery {
    pub id: String,
    pub profile: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub folder: String,
    pub sql: String,
    #[serde(default)]
    pub connection: Option<String>,
    #[serde(default)]
    pub database: Option<String>,
    pub author: String,
    pub updated_by: String,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub revision: u64,
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub managed: bool,
    /// Earlier versions, newest first.
    #[serde(default)]
    pub versions: Vec<VersionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TeamProfile {
    pub id: String,
    pub name: String,
}

/// What this person may read.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TeamLibrary {
    pub queries: Vec<TeamQuery>,
    pub profiles: Vec<TeamProfile>,
    pub user: String,
}

/// A query as it is about to be saved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamDraft {
    pub name: String,
    pub sql: String,
    pub connection: Option<String>,
    pub database: Option<String>,
    /// `None` leaves what is there.
    pub description: Option<String>,
    pub folder: Option<String>,
    /// The revision it replaces.
    pub revision: u64,
}

impl TeamDraft {
    /// The query as it is, to change some of it.
    pub fn of(query: &TeamQuery) -> Self {
        Self {
            name: query.name.clone(),
            sql: query.sql.clone(),
            connection: query.connection.clone(),
            database: query.database.clone(),
            description: Some(query.description.clone()),
            folder: Some(query.folder.clone()),
            revision: query.revision,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkLimits {
    pub rows: u32,
    pub seconds: u32,
    pub at_once: u32,
}

impl Default for LinkLimits {
    fn default() -> Self {
        Self {
            rows: 1000,
            seconds: 30,
            at_once: 2,
        }
    }
}

/// One field of a link's form.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LinkParameter {
    pub name: String,
    pub label: String,
    /// `text`, `integer`, `number`, `date`, `datetime` or `boolean`.
    pub kind: String,
    pub required: bool,
    pub default: String,
    pub choices: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LinkDraft {
    pub title: String,
    pub description: String,
    /// `None` is everyone who can sign in to the server.
    pub people: Option<People>,
    pub limits: LinkLimits,
    pub days: Option<u32>,
    pub parameters: Vec<LinkParameter>,
    pub hide: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TeamLink {
    pub id: String,
    pub url: String,
    pub title: String,
    pub author: String,
    pub live: bool,
    pub limits: LinkLimits,
    #[serde(default)]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    /// The version of the query it runs.
    #[serde(default)]
    pub revision: Option<u64>,
}

#[derive(Clone)]
pub struct TeamClient {
    base: String,
    origin: String,
    key: String,
    http: Client,
}

impl std::fmt::Debug for TeamClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeamClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// Where a person makes a key for the server at `url`.
pub fn keys_page(url: &str) -> Result<String, TeamError> {
    Ok(format!("{}/library/keys", address(url)?.0))
}

/// The address without its last slash, and the origin the server expects.
/// The key travels with every request, so plain http stays on this computer.
fn address(url: &str) -> Result<(String, String), TeamError> {
    let url = Url::parse(url.trim()).map_err(|_| TeamError::Address)?;
    let here = match url.host_str() {
        Some("localhost") => true,
        Some(host) => host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback()),
        None => return Err(TeamError::Address),
    };
    let plain = url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !plain || !(url.scheme() == "https" || (url.scheme() == "http" && here)) {
        return Err(TeamError::Address);
    }
    Ok((
        url.as_str().trim_end_matches('/').to_string(),
        url.origin().ascii_serialization(),
    ))
}

impl TeamClient {
    pub fn new(url: &str, key: &str) -> Result<Self, TeamError> {
        let (base, origin) = address(url)?;
        let http = Client::new(Feature::TeamLibrary, |builder| {
            builder
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(60))
                // A sign-in page must not get the key, and is no answer.
                .redirect(reqwest::redirect::Policy::none())
        })
        .map_err(|e| TeamError::Unreachable(e.to_string()))?;
        Ok(Self {
            base,
            origin,
            key: key.trim().to_string(),
            http,
        })
    }

    pub fn address(&self) -> &str {
        &self.base
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &[&str],
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<T, TeamError> {
        let mut url = Url::parse(&self.base).map_err(|_| TeamError::Address)?;
        url.path_segments_mut()
            .map_err(|()| TeamError::Address)?
            .pop_if_empty()
            .push("api")
            .extend(path);
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        let mut request = self
            .http
            .request(method, url)
            .bearer_auth(&self.key)
            .header("origin", &self.origin);
        if let Some(body) = &body {
            request = request.json(body);
        }
        let unreachable = |e: reqwest::Error| {
            if is_blocked(&e) {
                return TeamError::Unreachable(error_text(&e));
            }
            // Without the address: it can hold the id of a link.
            TeamError::Unreachable(e.without_url().to_string())
        };
        let mut response = request.send().await.map_err(unreachable)?;
        let status = response.status();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
            if bytes.len() + chunk.len() > MAX_REPLY_BYTES {
                return Err(TeamError::NotTeamServer(status.as_u16()));
            }
            bytes.extend_from_slice(&chunk);
        }
        read_reply(status, &bytes)
    }

    /// Everything this person may read, narrowed by words and folder.
    pub async fn library(&self, words: &str, folder: &str) -> Result<TeamLibrary, TeamError> {
        let query = [("q", words), ("folder", folder)];
        self.call(Method::GET, &["queries"], &query, None).await
    }

    pub async fn query(&self, id: &str) -> Result<TeamQuery, TeamError> {
        self.call(Method::GET, &["queries", id], &[], None).await
    }

    pub async fn share(&self, profile: &str, draft: &TeamDraft) -> Result<TeamQuery, TeamError> {
        let query = [("profile", profile)];
        self.call(Method::POST, &["queries"], &query, Some(json!(draft)))
            .await
    }

    /// Save over the draft's revision, or [`TeamError::Changed`].
    pub async fn update(&self, id: &str, draft: &TeamDraft) -> Result<TeamQuery, TeamError> {
        self.call(Method::PUT, &["queries", id], &[], Some(json!(draft)))
            .await
    }

    /// The text of an earlier version.
    pub async fn version(&self, id: &str, version: u64) -> Result<String, TeamError> {
        #[derive(Deserialize)]
        struct Version {
            sql: String,
        }
        let version = version.to_string();
        let path = ["queries", id, "versions", version.as_str()];
        let found: Version = self.call(Method::GET, &path, &[], None).await?;
        Ok(found.sql)
    }

    pub async fn restore(
        &self,
        id: &str,
        version: u64,
        revision: u64,
    ) -> Result<TeamQuery, TeamError> {
        let body = json!({ "version": version, "revision": revision });
        self.call(Method::POST, &["queries", id, "restore"], &[], Some(body))
            .await
    }

    pub async fn delete(&self, id: &str, revision: u64) -> Result<TeamQuery, TeamError> {
        let revision = revision.to_string();
        let query = [("revision", revision.as_str())];
        self.call(Method::DELETE, &["queries", id], &query, None)
            .await
    }

    /// The query's page on the server, with who may see it.
    pub fn page(&self, id: &str) -> String {
        format!("{}/library/{id}", self.base)
    }

    /// The parameters a link to the query must ask for.
    pub async fn parameters(&self, id: &str) -> Result<Vec<String>, TeamError> {
        #[derive(Deserialize)]
        struct Names {
            names: Vec<String>,
        }
        let path = ["queries", id, "parameters"];
        let found: Names = self.call(Method::GET, &path, &[], None).await?;
        Ok(found.names)
    }

    pub async fn links(&self, id: &str) -> Result<Vec<TeamLink>, TeamError> {
        #[derive(Deserialize)]
        struct Links {
            links: Vec<TeamLink>,
        }
        let path = ["queries", id, "links"];
        let found: Links = self.call(Method::GET, &path, &[], None).await?;
        Ok(found.links)
    }

    pub async fn make_link(&self, id: &str, draft: &LinkDraft) -> Result<TeamLink, TeamError> {
        let path = ["queries", id, "links"];
        self.call(Method::POST, &path, &[], Some(json!(draft)))
            .await
    }

    pub async fn revoke_link(&self, id: &str) -> Result<TeamLink, TeamError> {
        self.call(Method::DELETE, &["links", id], &[], None).await
    }
}

fn read_reply<T: DeserializeOwned>(status: StatusCode, bytes: &[u8]) -> Result<T, TeamError> {
    let strange = || TeamError::NotTeamServer(status.as_u16());
    let mut value: Value = serde_json::from_slice(bytes).map_err(|_| strange())?;
    if status.is_success() {
        return serde_json::from_value(value).map_err(|_| strange());
    }
    let code = value["error"].as_str().ok_or_else(strange)?.to_string();
    if code == "changed"
        && let Ok(current) = serde_json::from_value(value["current"].take())
    {
        return Err(TeamError::Changed(Box::new(current)));
    }
    Err(TeamError::Refused(code))
}

/// Where the connection to the team server is kept.
#[derive(Debug, Clone)]
pub struct TeamConnection {
    file: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct SavedServer {
    url: String,
}

impl Default for TeamConnection {
    fn default() -> Self {
        let dir = dirs::config_dir().unwrap_or_else(std::env::temp_dir);
        Self::at(dir.join("SQLLY").join("team-server.json"))
    }
}

impl TeamConnection {
    pub fn at(file: PathBuf) -> Self {
        Self { file }
    }

    fn entry(url: &str) -> Result<keyring::Entry, TeamError> {
        keyring::Entry::new(KEYRING_SERVICE, url).map_err(|e| TeamError::Store(e.to_string()))
    }

    fn url(&self) -> Result<String, TeamError> {
        match std::fs::read(&self.file) {
            Ok(bytes) => serde_json::from_slice::<SavedServer>(&bytes)
                .map(|saved| saved.url)
                .map_err(|e| TeamError::Store(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(TeamError::NotConnected),
            Err(e) => Err(TeamError::Store(e.to_string())),
        }
    }

    /// The saved server, or [`TeamError::NotConnected`]. Reads the credential
    /// store: not for the UI thread.
    pub fn open(&self) -> Result<TeamClient, TeamError> {
        let url = self.url()?;
        match Self::entry(&url)?.get_password() {
            Ok(key) => TeamClient::new(&url, &key),
            Err(keyring::Error::NoEntry) => Err(TeamError::NotConnected),
            Err(e) => Err(TeamError::Store(e.to_string())),
        }
    }

    /// Keep a connection that was tried before.
    pub fn save(&self, client: &TeamClient) -> Result<(), TeamError> {
        let store = |e: std::io::Error| TeamError::Store(e.to_string());
        let before = self.url().ok().filter(|url| *url != client.base);
        Self::entry(&client.base)?
            .set_password(&client.key)
            .map_err(|e| TeamError::Store(e.to_string()))?;
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir).map_err(store)?;
        }
        let saved = SavedServer {
            url: client.base.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&saved).map_err(|e| store(e.into()))?;
        std::fs::write(&self.file, bytes).map_err(store)?;
        if let Some(before) = before {
            let _ = Self::entry(&before)?.delete_credential();
        }
        Ok(())
    }

    /// Forget the server and its key. The key itself stays valid until it is
    /// revoked on the server's page.
    pub fn forget(&self) -> Result<(), TeamError> {
        let url = match self.url() {
            Ok(url) => url,
            Err(TeamError::NotConnected) => return Ok(()),
            Err(e) => return Err(e),
        };
        match Self::entry(&url)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => return Err(TeamError::Store(e.to_string())),
        }
        std::fs::remove_file(&self.file).map_err(|e| TeamError::Store(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn offline_nothing_goes_to_the_team_server() {
        let _offline = sqlly_ai::outbound::OfflineHere::start();
        let client = TeamClient::new("https://sql.example.invalid", "key").unwrap();
        let said = TeamError::Unreachable(sqlly_ai::outbound::NotSent::Offline.to_string());
        assert_eq!(client.library("", "").await, Err(said.clone()));
        assert_eq!(client.links("q").await, Err(said));
    }

    #[test]
    fn a_key_only_goes_to_an_https_address_or_this_computer() {
        for (url, base, origin) in [
            (
                "https://sql.example.com/team/",
                "https://sql.example.com/team",
                "https://sql.example.com",
            ),
            (
                "http://localhost:8080",
                "http://localhost:8080",
                "http://localhost:8080",
            ),
            (
                "http://[::1]:8080/",
                "http://[::1]:8080",
                "http://[::1]:8080",
            ),
            // The server compares the origin letter by letter.
            (
                "HTTPS://SQL.Example.com:443/Team/",
                "https://sql.example.com/Team",
                "https://sql.example.com",
            ),
            (
                "https://SQL.example.com:8443/team",
                "https://sql.example.com:8443/team",
                "https://sql.example.com:8443",
            ),
        ] {
            assert_eq!(address(url), Ok((base.into(), origin.into())), "{url}");
        }
        for url in [
            "http://sql.example.com",
            "http://localhost.example.com",
            "https://user:pw@sql.example.com",
            "sql.example.com",
            "ftp://localhost",
        ] {
            assert_eq!(address(url), Err(TeamError::Address), "{url}");
        }
    }

    #[test]
    fn a_reply_is_a_value_a_reason_or_not_from_a_team_server() {
        let ok = |status: u16, body: &str| {
            read_reply::<Value>(StatusCode::from_u16(status).unwrap(), body.as_bytes())
        };
        assert_eq!(ok(200, r#"{"a":1}"#).unwrap()["a"], 1);
        assert_eq!(
            ok(403, r#"{"error":"not_yours"}"#),
            Err(TeamError::Refused("not_yours".into()))
        );
        assert_eq!(ok(302, "<html>sign in"), Err(TeamError::NotTeamServer(302)));
        let changed = json!({ "error": "changed", "current": {
            "id": "q", "profile": "p", "name": "n", "sql": "select 2", "author": "ana",
            "updatedBy": "bo", "updatedAt": "2026-12-24T00:00:00Z", "revision": 4,
        } });
        let Err(TeamError::Changed(current)) = ok(409, &changed.to_string()) else {
            panic!("a conflict");
        };
        assert_eq!((current.revision, current.sql.as_str()), (4, "select 2"));
        // Rights are never assumed.
        assert!(!current.editable && !current.managed);
    }

    #[test]
    fn the_key_is_kept_in_the_credential_store_and_never_shown() {
        keyring::mock::install();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("team-server.json");
        let kept = TeamConnection::at(file.clone());
        assert_eq!(kept.open().unwrap_err(), TeamError::NotConnected);
        let client = TeamClient::new("https://sql.example.com", "sqlly_lib_secret").unwrap();
        kept.save(&client).unwrap();
        assert!(
            !std::fs::read_to_string(&file)
                .unwrap()
                .contains("sqlly_lib")
        );
        assert!(!format!("{client:?}").contains("sqlly_lib"));
        assert_eq!(kept.open().unwrap().key, "sqlly_lib_secret");
        kept.forget().unwrap();
        assert_eq!(kept.open().unwrap_err(), TeamError::NotConnected);
    }
}

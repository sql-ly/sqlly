//! Databricks sign-in: a browser sign-in with the customer's own OAuth client
//! id, and a service principal.
//!
//! The tokens of a browser sign-in are kept in the OS credential store. A
//! service principal's are kept in memory only, since a new one can be had
//! without asking anybody.
//!
//! Databricks replaces the refresh token on every use, so two refreshes at
//! once, or one given up half way, would sign the user out. One runs at a
//! time per sign-in, and it runs to its end even when its caller goes away.
//!
//! Only [`sign_in_with_browser`] opens a browser, and only a user action may
//! call it. Everything else answers "sign in again" instead.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::FutureExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlly_core::warehouse::is_warehouse_host;
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, DisplayMessage, SecretRef, StudioError,
    WarehouseAuth,
};
use sqlly_engines::databricks::TokenRefresher;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::CloudToken;
use crate::security::authorize_url::{code_challenge_s256, generate_code_verifier, generate_state};

/// The REST API behind the explorer needs more than the `sql` scope.
const SERVICE_SCOPE: &str = "all-apis";
const BROWSER_SCOPE: &str = "all-apis offline_access";

/// The port in Databricks' own examples, so the likeliest one registered.
pub const DEFAULT_REDIRECT_PORT: u16 = 8020;

/// Databricks's built-in public OAuth client for interactive sign-in, so users
/// can sign in without Account Admin privileges to register a custom OAuth app.
pub const DEFAULT_BROWSER_CLIENT_ID: &str = "databricks-cli";

const KEYRING_SERVICE: &str = "SQLLY.databricks";

/// Tokens last an hour. One is replaced this long before it ends, so it
/// outlives the calls it is handed to.
const REFRESH_EARLY: Duration = Duration::from_secs(5 * 60);

const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_CALLBACK_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DatabricksAuthError {
    #[error("Sign in to Databricks in the browser to use this connection.")]
    SignInNeeded,
    #[error(
        "Browser sign-in needs the client id of an OAuth app from your Databricks account console. Enter one in the connection, or use an access token."
    )]
    ClientIdMissing,
    #[error(
        "\"{0}\" is not a Databricks workspace address, so SQLLY did not send the sign-in there."
    )]
    NotAWorkspace(String),
    #[error("Port {port} is in use, so the browser could not report back: {detail}")]
    PortInUse { port: u16, detail: String },
    #[error("Databricks did not give SQLLY a token: {0}")]
    Refused(String),
    #[error("The browser sign-in was not finished in time.")]
    TimedOut,
}

impl DatabricksAuthError {
    pub fn message(&self) -> DisplayMessage {
        let key = match self {
            Self::SignInNeeded => "services.cloud_auth.errors.databricks_sign_in_needed",
            Self::ClientIdMissing => "services.cloud_auth.errors.databricks_client_id",
            Self::NotAWorkspace(_) => "services.cloud_auth.errors.databricks_not_a_workspace",
            Self::PortInUse { .. } => "services.cloud_auth.errors.databricks_port_in_use",
            Self::Refused(_) => "services.cloud_auth.errors.databricks_refused",
            Self::TimedOut => "services.cloud_auth.errors.databricks_sign_in_timeout",
        };
        let message = DisplayMessage::new(key, self.to_string());
        match self {
            Self::NotAWorkspace(server) => message.with_arg("server", server.as_str()),
            Self::PortInUse { port, detail } => message
                .with_arg("port", port.to_string())
                .with_arg("detail", detail.as_str()),
            Self::Refused(detail) => message.with_arg("detail", detail.as_str()),
            _ => message,
        }
    }

    pub fn into_studio(self) -> StudioError {
        StudioError::AuthenticationMessage(self.message())
    }
}

type Result<T> = std::result::Result<T, DatabricksAuthError>;

fn refused(error: impl std::fmt::Display) -> DatabricksAuthError {
    DatabricksAuthError::Refused(error.to_string())
}

/// The profile's token, or `None` when the profile does not sign in to
/// Databricks through this module (a pasted access token, for one). Never
/// opens a browser.
pub async fn token_for_profile(profile: &ConnectionProfile) -> Result<Option<CloudToken>> {
    Auth::shared().token(profile, None).await
}

/// A token to use instead of `rejected`, which the server answered 401 to.
pub async fn refresh_after_rejection(
    profile: &ConnectionProfile,
    rejected: &str,
) -> Result<Option<CloudToken>> {
    Auth::shared().token(profile, Some(rejected)).await
}

/// For `DatabricksClient::with_token_refresher`: keeps a run alive past the
/// end of the token it began with. `None` for sign-ins that cannot be renewed.
pub fn token_refresher(profile: &ConnectionProfile) -> Option<TokenRefresher> {
    if !matches!(profile.authentication, AuthenticationType::Warehouse(_)) {
        return None;
    }
    let handed_out = Arc::new(Mutex::new(
        profile.runtime_cloud_iam_token.clone().unwrap_or_default(),
    ));
    let profile = profile.clone();
    Some(Arc::new(move || {
        let (profile, handed_out) = (profile.clone(), Arc::clone(&handed_out));
        async move {
            let rejected = locked(&handed_out).clone();
            let token = refresh_after_rejection(&profile, &rejected)
                .await
                .and_then(|token| token.ok_or(DatabricksAuthError::SignInNeeded))
                .map_err(DatabricksAuthError::into_studio)?;
            *locked(&handed_out) = token.value.clone();
            Ok(token.value)
        }
        .boxed()
    }))
}

/// Text of the pages the browser shows when the sign-in ends.
#[derive(Debug, Clone)]
pub struct SignInPages {
    pub done: String,
    pub failed: String,
}

impl Default for SignInPages {
    fn default() -> Self {
        Self {
            done: "You are signed in. You can close this tab and return to SQLLY.".to_string(),
            failed: "The sign-in did not finish. Return to SQLLY to try again.".to_string(),
        }
    }
}

/// Sign in through the system browser. Call this only for a user action.
/// `open_url` opens the address it is given. Dropping the future gives up.
pub async fn sign_in_with_browser(
    profile: &ConnectionProfile,
    open_url: impl FnOnce(&str) -> std::result::Result<(), String> + Send,
    pages: SignInPages,
) -> Result<CloudToken> {
    Auth::shared().sign_in(profile, open_url, pages).await
}

/// Delete what SQLLY keeps for the profile's sign-in.
pub async fn forget(profile: &ConnectionProfile) -> Result<()> {
    Auth::shared().forget(profile).await
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Blocking; called off the async threads.
trait TokenStore: Send + Sync {
    fn get(&self, name: &str) -> Option<String>;
    fn set(&self, name: &str, value: &str) -> std::result::Result<(), String>;
    fn delete(&self, name: &str);
}

struct OsKeyring;

impl TokenStore for OsKeyring {
    fn get(&self, name: &str) -> Option<String> {
        keyring::Entry::new(KEYRING_SERVICE, name)
            .and_then(|entry| entry.get_password())
            .ok()
    }

    fn set(&self, name: &str, value: &str) -> std::result::Result<(), String> {
        keyring::Entry::new(KEYRING_SERVICE, name)
            .and_then(|entry| entry.set_password(value))
            .map_err(|error| error.to_string())
    }

    fn delete(&self, name: &str) {
        let _ =
            keyring::Entry::new(KEYRING_SERVICE, name).and_then(|entry| entry.delete_credential());
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work).await.map_err(refused)
}

/// Who signs in, and where. Holds secrets: deliberately without `Debug`.
#[derive(Clone)]
struct Identity {
    /// Names the stored tokens. A digest, so the store's entry names say
    /// nothing about the account.
    key: String,
    base_url: String,
    client_id: String,
    client_secret: String,
    is_browser: bool,
}

fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

async fn resolve(secret: &SecretRef) -> Result<String> {
    if secret.is_empty_in_memory() {
        return Ok(String::new());
    }
    let secret = secret.clone();
    blocking(move || secret.resolve()).await?.map_err(refused)
}

fn workspace_url(server: &str) -> Result<String> {
    let server = server.trim();
    let host = server
        .strip_prefix("https://")
        .unwrap_or(server)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if is_warehouse_host(DatabaseType::Databricks, &host) {
        Ok(format!("https://{host}"))
    } else {
        Err(DatabricksAuthError::NotAWorkspace(server.to_string()))
    }
}

/// Whether `server` is an Azure Databricks workspace host (`*.azuredatabricks.net`,
/// `*.databricks.azure.us`, `*.databricks.azure.cn`), which may delegate OIDC
/// sign-in through Entra ID or workspace discovery.
pub fn is_azure_databricks_host(server: &str) -> bool {
    let server = server.trim();
    let host = server
        .strip_prefix("https://")
        .unwrap_or(server)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !is_warehouse_host(DatabaseType::Databricks, &host) {
        return false;
    }
    [
        ".azuredatabricks.net",
        ".databricks.azure.us",
        ".databricks.azure.cn",
    ]
    .iter()
    .any(|suffix| host.len() > suffix.len() && host.ends_with(suffix))
}

/// OAuth/OIDC authorization and token endpoints for a Databricks workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcEndpoints {
    pub authorization_endpoint: String,
    pub token_endpoint: String,
}

impl OidcEndpoints {
    /// Standard workspace OIDC fallback when discovery metadata is absent.
    pub fn default_for(base_url: &str) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            authorization_endpoint: format!("{base}/oidc/v1/authorize"),
            token_endpoint: format!("{base}/oidc/v1/token"),
        }
    }
}

fn is_safe_endpoint_url(endpoint: &str, allow_loopback_http: bool) -> bool {
    let Ok(parsed) = url::Url::parse(endpoint) else {
        return false;
    };
    match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        "http" if allow_loopback_http => {
            matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
        }
        _ => false,
    }
}

fn parse_oidc_metadata(body: &[u8], base_url: &str) -> Option<OidcEndpoints> {
    let value: Value = serde_json::from_slice(body).ok()?;
    let authorization_endpoint = text(&value, "authorization_endpoint")?;
    let token_endpoint = text(&value, "token_endpoint")?;
    let allow_loopback = base_url.starts_with("http://127.0.0.1:");
    if !is_safe_endpoint_url(&authorization_endpoint, allow_loopback)
        || !is_safe_endpoint_url(&token_endpoint, allow_loopback)
    {
        return None;
    }
    Some(OidcEndpoints {
        authorization_endpoint,
        token_endpoint,
    })
}

/// Discover OIDC endpoints from `{base_url}/.well-known/oauth-authorization-server`
/// (with secondary check at `{base_url}/oidc/.well-known/oauth-authorization-server`),
/// falling back to `{base_url}/oidc/v1/{authorize,token}` on any error or missing field.
pub async fn discover_oidc_endpoints(http: &reqwest::Client, base_url: &str) -> OidcEndpoints {
    let base = base_url.trim_end_matches('/');
    for path in [
        "/.well-known/oauth-authorization-server",
        "/oidc/.well-known/oauth-authorization-server",
    ] {
        let url = format!("{base}{path}");
        let Ok(response) = http
            .get(&url)
            .header("Accept", "application/json")
            .send()
            .await
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Ok(bytes) = response.bytes().await else {
            continue;
        };
        if bytes.len() <= MAX_REPLY_BYTES
            && let Some(endpoints) = parse_oidc_metadata(&bytes, base)
        {
            return endpoints;
        }
    }
    OidcEndpoints::default_for(base)
}

/// What a sign-in has at the moment. Dropped with the app.
#[derive(Default)]
struct Held {
    access: Option<CloudToken>,
    /// Also kept here, so a sign-in lasts until the app closes even when the
    /// credential store refuses it.
    refresh: Option<String>,
}

type Slot = Arc<tokio::sync::Mutex<Held>>;

struct Auth {
    http: std::result::Result<reqwest::Client, String>,
    store: Arc<dyn TokenStore>,
    /// One slot per sign-in; holding it is what keeps refreshes apart.
    slots: Mutex<HashMap<String, Slot>>,
    /// Cached OIDC discovery endpoints per workspace base URL.
    oidc_cache: Mutex<HashMap<String, OidcEndpoints>>,
    /// A scripted server on this machine, for tests.
    loopback: Option<String>,
}

fn access_entry(key: &str) -> String {
    format!("{key}.access")
}

fn refresh_entry(key: &str) -> String {
    format!("{key}.refresh")
}

fn encode_stored(token: &CloudToken) -> String {
    let expires = token
        .expires_at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    json!({ "token": token.value, "expires": expires }).to_string()
}

fn decode_stored(stored: &str) -> Option<CloudToken> {
    let stored: Value = serde_json::from_str(stored).ok()?;
    Some(CloudToken {
        value: text(&stored, "token")?,
        expires_at: UNIX_EPOCH.checked_add(Duration::from_secs(stored["expires"].as_u64()?))?,
    })
}

fn text(value: &Value, name: &str) -> Option<String> {
    value[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

impl Auth {
    fn new(store: Arc<dyn TokenStore>, loopback: Option<String>) -> Arc<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut builder = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            // A redirect would carry the secret to another host.
            .redirect(reqwest::redirect::Policy::none());
        if loopback.is_some() {
            builder = builder.no_proxy();
        }
        Arc::new(Self {
            http: builder.build().map_err(|error| error.to_string()),
            store,
            slots: Mutex::default(),
            oidc_cache: Mutex::default(),
            loopback,
        })
    }

    async fn oidc_endpoints(&self, base_url: &str) -> OidcEndpoints {
        if self.loopback.is_some() {
            return OidcEndpoints::default_for(base_url);
        }
        if let Some(cached) = locked(&self.oidc_cache).get(base_url).cloned() {
            return cached;
        }
        let discovered = match &self.http {
            Ok(http) => discover_oidc_endpoints(http, base_url).await,
            Err(_) => OidcEndpoints::default_for(base_url),
        };
        locked(&self.oidc_cache).insert(base_url.to_string(), discovered.clone());
        discovered
    }

    fn shared() -> &'static Arc<Self> {
        static SHARED: OnceLock<Arc<Auth>> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(Arc::new(OsKeyring), None))
    }

    async fn identity(&self, profile: &ConnectionProfile) -> Result<Option<Identity>> {
        if profile.database_type != DatabaseType::Databricks {
            return Ok(None);
        }
        let AuthenticationType::Warehouse(auth) = &profile.authentication else {
            return Ok(None);
        };
        let (client_id, secret, is_browser) = match auth {
            WarehouseAuth::BrowserOAuth {
                client_id,
                client_secret_ref,
                ..
            } => {
                let trimmed = client_id.trim();
                let effective = if trimmed.is_empty() {
                    DEFAULT_BROWSER_CLIENT_ID
                } else {
                    trimmed
                };
                (effective, client_secret_ref, true)
            }
            WarehouseAuth::ClientCredentials {
                client_id,
                secret_ref,
            } => (client_id.trim(), secret_ref, false),
            _ => return Ok(None),
        };
        if client_id.is_empty() {
            return Err(DatabricksAuthError::ClientIdMissing);
        }
        let base_url = match &self.loopback {
            Some(url) => url.clone(),
            None => workspace_url(&profile.server)?,
        };
        let client_secret = resolve(secret).await?;
        let key = if is_browser {
            // Two connections may sign in as different people with one client
            // id, so the connection is part of the key.
            digest(&[
                "browser",
                &base_url,
                client_id,
                &format!("{:?}", profile.id),
            ])
        } else {
            // With the secret in it, a wrong one cannot pass a connection
            // test on the token of the right one. This key stays in memory.
            digest(&["service", &base_url, client_id, &client_secret])
        };
        Ok(Some(Identity {
            key,
            base_url,
            client_id: client_id.to_string(),
            client_secret,
            is_browser,
        }))
    }

    fn slot(&self, key: &str) -> Slot {
        locked(&self.slots)
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    async fn read(&self, name: String) -> Result<Option<String>> {
        let store = Arc::clone(&self.store);
        blocking(move || store.get(&name)).await
    }

    /// Keep a token for the next start. A store that refuses costs the user a
    /// sign-in later, not this one.
    async fn keep(&self, name: String, value: String) {
        let store = Arc::clone(&self.store);
        if let Ok(Err(error)) = blocking(move || store.set(&name, &value)).await {
            tracing::warn!("a Databricks token was not stored: {error}");
        }
    }

    async fn drop_stored(&self, key: &str) -> Result<()> {
        let store = Arc::clone(&self.store);
        let names = [access_entry(key), refresh_entry(key)];
        blocking(move || names.iter().for_each(|name| store.delete(name))).await
    }

    async fn token(
        self: &Arc<Self>,
        profile: &ConnectionProfile,
        rejected: Option<&str>,
    ) -> Result<Option<CloudToken>> {
        let Some(identity) = self.identity(profile).await? else {
            return Ok(None);
        };
        let this = Arc::clone(self);
        let rejected = rejected.map(str::to_string);
        // On a task of its own: a cancelled run must not drop the reply that
        // carries the next refresh token.
        tokio::spawn(async move { this.current(&identity, rejected.as_deref()).await })
            .await
            .map_err(refused)?
            .map(Some)
    }

    async fn current(&self, identity: &Identity, rejected: Option<&str>) -> Result<CloudToken> {
        let usable = |token: &CloudToken| {
            token.is_fresh(REFRESH_EARLY) && rejected != Some(token.value.as_str())
        };
        let slot = self.slot(&identity.key);
        let mut held = slot.lock().await;
        if let Some(token) = held.access.as_ref().filter(|token| usable(token)) {
            return Ok(token.clone());
        }
        if !identity.is_browser {
            let form = [
                ("grant_type", "client_credentials"),
                ("scope", SERVICE_SCOPE),
            ];
            let token = access_token(&self.request(identity, &form).await?)?;
            held.access = Some(token.clone());
            return Ok(token);
        }
        if held.access.is_none()
            && let Some(stored) = self.read(access_entry(&identity.key)).await?
            && let Some(token) = decode_stored(&stored).filter(usable)
        {
            held.access = Some(token.clone());
            return Ok(token);
        }
        let refresh = match &held.refresh {
            Some(refresh) => refresh.clone(),
            None => self
                .read(refresh_entry(&identity.key))
                .await?
                .ok_or(DatabricksAuthError::SignInNeeded)?,
        };
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh.as_str()),
        ];
        match self.request(identity, &form).await {
            Ok(answer) => self.accept(identity, &mut held, &answer).await,
            Err(DatabricksAuthError::SignInNeeded) => {
                // This refresh token will not be taken again.
                *held = Held::default();
                self.drop_stored(&identity.key).await?;
                Err(DatabricksAuthError::SignInNeeded)
            }
            Err(error) => Err(error),
        }
    }

    /// Take over the tokens of a browser sign-in or its refresh.
    async fn accept(
        &self,
        identity: &Identity,
        held: &mut Held,
        answer: &Value,
    ) -> Result<CloudToken> {
        let token = access_token(answer)?;
        if let Some(refresh) = text(answer, "refresh_token") {
            self.keep(refresh_entry(&identity.key), refresh.clone())
                .await;
            held.refresh = Some(refresh);
        }
        self.keep(access_entry(&identity.key), encode_stored(&token))
            .await;
        held.access = Some(token.clone());
        Ok(token)
    }

    async fn forget(&self, profile: &ConnectionProfile) -> Result<()> {
        if let Some(identity) = self.identity(profile).await? {
            let slot = self.slot(&identity.key);
            let mut held = slot.lock().await;
            *held = Held::default();
            self.drop_stored(&identity.key).await?;
        }
        Ok(())
    }

    /// Ask the workspace's token endpoint. A client with a secret proves
    /// itself in the header; one without is named in the form.
    async fn request(&self, identity: &Identity, form: &[(&str, &str)]) -> Result<Value> {
        let names_client = identity.client_secret.is_empty();
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .extend_pairs(names_client.then_some(("client_id", &identity.client_id)))
            .finish();
        let endpoints = self.oidc_endpoints(&identity.base_url).await;
        let mut request = self
            .http
            .as_ref()
            .map_err(refused)?
            .post(&endpoints.token_endpoint)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json");
        if !names_client {
            request = request.header(
                "Authorization",
                format!(
                    "Basic {}",
                    STANDARD.encode(format!("{}:{}", identity.client_id, identity.client_secret))
                ),
            );
        }
        exchange(request.body(body)).await
    }

    async fn sign_in(
        &self,
        profile: &ConnectionProfile,
        open_url: impl FnOnce(&str) -> std::result::Result<(), String> + Send,
        pages: SignInPages,
    ) -> Result<CloudToken> {
        let AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth { redirect_port, .. }) =
            &profile.authentication
        else {
            return Err(refused("this connection does not use browser sign-in"));
        };
        let Some(identity) = self.identity(profile).await? else {
            return Err(refused("this is not a Databricks connection"));
        };
        let port = redirect_port.unwrap_or(DEFAULT_REDIRECT_PORT);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
            .await
            .map_err(|error| DatabricksAuthError::PortInUse {
                port,
                detail: error.to_string(),
            })?;
        let port = listener.local_addr().map_err(refused)?.port();
        // Spelled as Databricks documents it: the registered address has to
        // match to the letter.
        let redirect = format!("http://localhost:{port}");
        let state = generate_state();
        let verifier = generate_code_verifier();
        let endpoints = self.oidc_endpoints(&identity.base_url).await;
        let address = url::Url::parse_with_params(
            &endpoints.authorization_endpoint,
            [
                ("client_id", identity.client_id.as_str()),
                ("redirect_uri", redirect.as_str()),
                ("response_type", "code"),
                ("state", state.as_str()),
                ("code_challenge", code_challenge_s256(&verifier).as_str()),
                ("code_challenge_method", "S256"),
                ("scope", BROWSER_SCOPE),
            ],
        )
        .map_err(refused)?;
        open_url(address.as_str()).map_err(refused)?;
        let code = tokio::time::timeout(SIGN_IN_TIMEOUT, wait_for_code(listener, state, pages))
            .await
            .map_err(|_| DatabricksAuthError::TimedOut)??;
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", verifier.as_str()),
            ("redirect_uri", redirect.as_str()),
            ("scope", BROWSER_SCOPE),
        ];
        let answer = self.request(&identity, &form).await?;
        let slot = self.slot(&identity.key);
        let mut held = slot.lock().await;
        self.accept(&identity, &mut held, &answer).await
    }
}

fn access_token(answer: &Value) -> Result<CloudToken> {
    let value = text(answer, "access_token").ok_or_else(|| refused("the answer has no token"))?;
    // Without a lifetime the token is used once and not trusted later.
    let lifetime = answer["expires_in"].as_u64().unwrap_or(0);
    Ok(CloudToken {
        value,
        expires_at: SystemTime::now() + Duration::from_secs(lifetime.min(24 * 60 * 60)),
    })
}

/// Send and read one JSON answer. Errors carry the server's words, never the
/// request's.
async fn exchange(request: reqwest::RequestBuilder) -> Result<Value> {
    let transport = |error: reqwest::Error| refused(error.without_url());
    let mut response = request.send().await.map_err(transport)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > MAX_REPLY_BYTES {
            return Err(refused("the answer is too large"));
        }
        body.extend_from_slice(&chunk);
    }
    let answer: Option<Value> = serde_json::from_slice(&body).ok();
    if status.is_success() {
        return answer.ok_or_else(|| refused("the answer is not complete JSON"));
    }
    let answer = answer.unwrap_or_default();
    let code = text(&answer, "error");
    if code.as_deref() == Some("invalid_grant") {
        return Err(DatabricksAuthError::SignInNeeded);
    }
    Err(refused(
        text(&answer, "error_description")
            .or_else(|| text(&answer, "message"))
            .or(code)
            .unwrap_or_else(|| format!("HTTP {}", status.as_u16())),
    ))
}

/// Wait for the redirect that carries our `state`. Browsers open spare
/// connections and ask for icons, and any page can call this port, so every
/// connection is read on its own and anything else is ignored.
async fn wait_for_code(
    listener: tokio::net::TcpListener,
    state: String,
    pages: SignInPages,
) -> Result<String> {
    let (answers, mut answer) = tokio::sync::mpsc::channel::<Result<String>>(1);
    let mut connections = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(answer) = answer.recv() => {
                // Let the browser receive its page.
                let drain = async { while connections.join_next().await.is_some() {} };
                let _ = tokio::time::timeout(Duration::from_millis(500), drain).await;
                return answer;
            }
            accepted = listener.accept() => {
                let Ok((socket, _)) = accepted else { continue };
                let (answers, state, pages) = (answers.clone(), state.clone(), pages.clone());
                connections.spawn(async move {
                    read_callback(socket, &state, &pages, &answers).await;
                });
            }
        }
    }
}

async fn read_callback(
    mut socket: tokio::net::TcpStream,
    state: &str,
    pages: &SignInPages,
    answers: &tokio::sync::mpsc::Sender<Result<String>>,
) {
    let mut request = Vec::new();
    let mut buffer = [0u8; 1024];
    while !request.windows(2).any(|pair| pair == b"\r\n") {
        match socket.read(&mut buffer).await {
            Ok(read) if read > 0 && request.len() < MAX_CALLBACK_BYTES => {
                request.extend_from_slice(&buffer[..read]);
            }
            _ => return,
        }
    }
    let request = String::from_utf8_lossy(&request);
    let answer = callback_answer(request.lines().next().unwrap_or_default(), state);
    let (status, page) = match &answer {
        Some(Ok(_)) => ("200 OK", pages.done.as_str()),
        Some(Err(_)) => ("200 OK", pages.failed.as_str()),
        None => ("404 Not Found", ""),
    };
    let page = page
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let body = format!("<!doctype html><meta charset=utf-8><title>SQLLY</title><p>{page}</p>");
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if let Some(answer) = answer {
        let _ = answers.try_send(answer);
    }
    let _ = socket.write_all(reply.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// The code or refusal in a request line, or `None` when the request is not
/// the redirect this sign-in waits for.
fn callback_answer(request_line: &str, state: &str) -> Option<Result<String>> {
    let target = request_line.strip_prefix("GET ")?.split(' ').next()?;
    let (path, query) = target.split_once('?')?;
    if path != "/" {
        return None;
    }
    let find = |name: &str| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
    };
    if find("state")? != state {
        return None;
    }
    if let Some(error) = find("error") {
        return Some(Err(refused(find("error_description").unwrap_or(error))));
    }
    find("code").map(Ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MemoryStore {
        entries: Mutex<HashMap<String, String>>,
        is_full: bool,
    }

    impl TokenStore for MemoryStore {
        fn get(&self, name: &str) -> Option<String> {
            locked(&self.entries).get(name).cloned()
        }
        fn set(&self, name: &str, value: &str) -> std::result::Result<(), String> {
            if self.is_full {
                return Err("too long".to_string());
            }
            locked(&self.entries).insert(name.to_string(), value.to_string());
            Ok(())
        }
        fn delete(&self, name: &str) {
            locked(&self.entries).remove(name);
        }
    }

    type Requests = Arc<Mutex<Vec<String>>>;

    /// A token endpoint that gives the scripted replies in order, and the
    /// last one from then on.
    async fn token_server(replies: Vec<(u16, &'static str)>) -> (String, Requests) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Requests::default();
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request);
                    let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let content_length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, length)| length.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        content_length <= body.len()
                    });
                    if complete || read == 0 {
                        break;
                    }
                }
                let turn = {
                    let mut log = locked(&log);
                    log.push(String::from_utf8_lossy(&request).into_owned());
                    log.len() - 1
                };
                let (status, body) = replies[turn.min(replies.len() - 1)];
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn profile(auth: WarehouseAuth) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "Databricks",
            "dbc-1.cloud.databricks.com",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Databricks;
        profile.authentication = AuthenticationType::Warehouse(auth);
        profile
    }

    fn browser() -> ConnectionProfile {
        profile(WarehouseAuth::BrowserOAuth {
            client_id: "customer-app".to_string(),
            redirect_port: Some(0),
            client_secret_ref: SecretRef::empty_in_memory(),
            impersonate: None,
        })
    }

    fn service() -> ConnectionProfile {
        profile(WarehouseAuth::ClientCredentials {
            client_id: "principal".to_string(),
            secret_ref: SecretRef::empty_in_memory(),
        })
    }

    const FIRST: &str = r#"{"access_token":"a1","refresh_token":"r1","expires_in":3600}"#;
    const SECOND: &str = r#"{"access_token":"a2","refresh_token":"r2","expires_in":3600}"#;

    async fn with_refresh_token(auth: &Auth, profile: &ConnectionProfile, token: &str) -> String {
        let key = auth.identity(profile).await.unwrap().unwrap().key;
        auth.store.set(&refresh_entry(&key), token).unwrap();
        key
    }

    #[tokio::test]
    async fn a_background_call_asks_for_a_sign_in_instead_of_opening_a_browser() {
        let (url, seen) = token_server(vec![(200, FIRST)]).await;
        let auth = Auth::new(Arc::new(MemoryStore::default()), Some(url));
        assert_eq!(
            auth.token(&browser(), None).await.unwrap_err(),
            DatabricksAuthError::SignInNeeded
        );
        assert!(locked(&seen).is_empty());
    }

    #[tokio::test]
    async fn callers_at_the_same_time_share_one_refresh_and_the_new_token_is_kept() {
        let (url, seen) = token_server(vec![(200, SECOND)]).await;
        let auth = Auth::new(Arc::new(MemoryStore::default()), Some(url));
        let profile = browser();
        let key = with_refresh_token(&auth, &profile, "r1").await;
        let (one, two) = tokio::join!(auth.token(&profile, None), auth.token(&profile, None));
        assert_eq!(one.unwrap().unwrap().value, "a2");
        assert_eq!(two.unwrap().unwrap().value, "a2");
        assert_eq!(locked(&seen).len(), 1);
        assert!(locked(&seen)[0].contains("refresh_token=r1"));
        assert!(locked(&seen)[0].contains("client_id=customer-app"));
        assert_eq!(
            auth.store.get(&refresh_entry(&key)).as_deref(),
            Some("r2"),
            "the old refresh token no longer works"
        );
    }

    #[tokio::test]
    async fn a_rejected_token_is_replaced_and_a_dead_sign_in_is_forgotten() {
        let (url, seen) = token_server(vec![
            (200, FIRST),
            (200, SECOND),
            (400, r#"{"error":"invalid_grant"}"#),
        ])
        .await;
        let auth = Auth::new(Arc::new(MemoryStore::default()), Some(url));
        let profile = browser();
        let key = with_refresh_token(&auth, &profile, "r0").await;
        let token = async |rejected: Option<&str>| auth.token(&profile, rejected).await;
        assert_eq!(token(None).await.unwrap().unwrap().value, "a1");
        assert_eq!(token(Some("a1")).await.unwrap().unwrap().value, "a2");
        assert_eq!(token(Some("a1")).await.unwrap().unwrap().value, "a2");
        assert_eq!(locked(&seen).len(), 2);
        assert_eq!(
            token(Some("a2")).await.unwrap_err(),
            DatabricksAuthError::SignInNeeded
        );
        assert_eq!(auth.store.get(&refresh_entry(&key)), None);
    }

    #[tokio::test]
    async fn an_outage_does_not_sign_the_user_out() {
        let (url, _) = token_server(vec![(503, "<html>busy</html>"), (200, SECOND)]).await;
        let auth = Auth::new(Arc::new(MemoryStore::default()), Some(url));
        let profile = browser();
        with_refresh_token(&auth, &profile, "r1").await;
        assert_eq!(
            auth.token(&profile, None).await.unwrap_err(),
            refused("HTTP 503")
        );
        assert_eq!(
            auth.token(&profile, None).await.unwrap().unwrap().value,
            "a2"
        );
    }

    #[tokio::test]
    async fn a_cut_off_answer_is_an_error() {
        let (url, _) = token_server(vec![(200, r#"{"access_token":"a"#)]).await;
        let auth = Auth::new(Arc::new(MemoryStore::default()), Some(url));
        assert_eq!(
            auth.token(&service(), None).await.unwrap_err(),
            refused("the answer is not complete JSON")
        );
    }

    #[tokio::test]
    async fn a_service_principal_token_is_reused_and_never_stored() {
        let (url, seen) =
            token_server(vec![(200, r#"{"access_token":"m","expires_in":3600}"#)]).await;
        let store = Arc::new(MemoryStore::default());
        let auth = Auth::new(store.clone(), Some(url));
        for _ in 0..2 {
            assert_eq!(
                auth.token(&service(), None).await.unwrap().unwrap().value,
                "m"
            );
        }
        assert_eq!(locked(&seen).len(), 1);
        assert!(
            locked(&seen)[0].contains("grant_type=client_credentials&scope=all-apis"),
            "{}",
            locked(&seen)[0]
        );
        assert!(locked(&store.entries).is_empty());
    }

    #[tokio::test]
    async fn a_client_secret_goes_into_the_header_only() {
        let (url, seen) = token_server(vec![(200, FIRST)]).await;
        let auth = Auth::new(Arc::new(MemoryStore::default()), Some(url.clone()));
        let identity = Identity {
            key: String::new(),
            base_url: url,
            client_id: "principal".to_string(),
            client_secret: "hidden".to_string(),
            is_browser: false,
        };
        auth.current(&identity, None).await.unwrap();
        let request = locked(&seen)[0].clone();
        assert!(request.contains(&STANDARD.encode("principal:hidden")));
        assert!(!request.contains("hidden"));
    }

    #[tokio::test]
    async fn a_browser_sign_in_survives_stray_requests_and_a_full_credential_store() {
        let (url, seen) = token_server(vec![(200, FIRST)]).await;
        let store = Arc::new(MemoryStore {
            is_full: true,
            ..MemoryStore::default()
        });
        let auth = Auth::new(store, Some(url));
        let profile = browser();
        let visit = |address: &str| {
            let address = url::Url::parse(address).unwrap();
            let find = |name: &str| {
                address
                    .query_pairs()
                    .find(|(key, _)| key == name)
                    .unwrap()
                    .1
                    .into_owned()
            };
            assert_eq!(address.path(), "/oidc/v1/authorize");
            assert_eq!(find("client_id"), "customer-app");
            assert_eq!(find("code_challenge_method"), "S256");
            assert_eq!(find("scope"), "all-apis offline_access");
            let port: u16 = find("redirect_uri")
                .strip_prefix("http://localhost:")
                .unwrap()
                .parse()
                .unwrap();
            let state = find("state");
            tokio::spawn(async move {
                for target in [
                    "/favicon.ico".to_string(),
                    "/?code=evil&state=guess".to_string(),
                    format!("/?code=good&state={state}"),
                ] {
                    let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port))
                        .await
                        .unwrap();
                    let request = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n");
                    socket.write_all(request.as_bytes()).await.unwrap();
                    let mut page = Vec::new();
                    let _ = socket.read_to_end(&mut page).await;
                }
            });
            Ok(())
        };
        let token = auth
            .sign_in(&profile, visit, SignInPages::default())
            .await
            .unwrap();
        assert_eq!(token.value, "a1");
        assert!(locked(&seen)[0].contains("code=good&code_verifier="));
        // The store refused both tokens, but this session goes on.
        assert_eq!(
            auth.token(&profile, None).await.unwrap().unwrap().value,
            "a1"
        );
    }

    #[test]
    fn a_refusal_in_the_browser_is_reported() {
        assert_eq!(
            callback_answer(
                "GET /?state=s&error=access_denied&error_description=No+way HTTP/1.1",
                "s"
            ),
            Some(Err(refused("No way")))
        );
        assert_eq!(callback_answer("GET /?code=c HTTP/1.1", "s"), None);
    }

    #[tokio::test]
    async fn credentials_go_to_workspaces_only() {
        let auth = Auth::new(Arc::new(MemoryStore::default()), None);
        let mut elsewhere = service();
        for server in [
            "example.com",
            "dbc-1.cloud.databricks.com.example.com",
            "x@evil.com",
        ] {
            elsewhere.server = server.to_string();
            assert_eq!(
                auth.token(&elsewhere, None).await.unwrap_err(),
                DatabricksAuthError::NotAWorkspace(server.to_string())
            );
        }
        let mut nameless_service = service();
        nameless_service.authentication =
            AuthenticationType::Warehouse(WarehouseAuth::ClientCredentials {
                client_id: " ".to_string(),
                secret_ref: SecretRef::empty_in_memory(),
            });
        assert_eq!(
            auth.token(&nameless_service, None).await.unwrap_err(),
            DatabricksAuthError::ClientIdMissing
        );

        let mut default_browser = browser();
        default_browser.authentication =
            AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
                client_id: " ".to_string(),
                redirect_port: None,
                client_secret_ref: SecretRef::empty_in_memory(),
                impersonate: None,
            });
        let identity = auth
            .identity(&default_browser)
            .await
            .unwrap()
            .expect("browser oauth identity");
        assert_eq!(identity.client_id, DEFAULT_BROWSER_CLIENT_ID);
        assert_eq!(
            auth.token(&default_browser, None).await.unwrap_err(),
            DatabricksAuthError::SignInNeeded
        );
    }

    #[test]
    fn azure_databricks_hosts_are_detected() {
        for azure in [
            "adb-1234567890.12.azuredatabricks.net",
            "https://ADB-123.4.AzureDatabricks.net/",
            "adb-99.1.databricks.azure.us",
            "adb-99.1.databricks.azure.cn",
        ] {
            assert!(is_azure_databricks_host(azure), "{azure}");
        }
        for other in [
            "dbc-1.cloud.databricks.com",
            "123.gcp.databricks.com",
            "azuredatabricks.net",
            "adb-1.azuredatabricks.net.evil.test",
            "",
        ] {
            assert!(!is_azure_databricks_host(other), "{other}");
        }
    }

    #[tokio::test]
    async fn oidc_discovery_uses_well_known_metadata_and_falls_back_cleanly() {
        let http = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Server advertising Entra ID / custom OIDC endpoints at /.well-known/oauth-authorization-server.
        let metadata = r#"{"authorization_endpoint":"https://login.microsoftonline.com/tenant/oauth2/v2.0/authorize","token_endpoint":"https://login.microsoftonline.com/tenant/oauth2/v2.0/token"}"#;
        let (url, seen) = token_server(vec![(200, metadata)]).await;
        let endpoints = discover_oidc_endpoints(&http, &url).await;
        assert_eq!(
            endpoints,
            OidcEndpoints {
                authorization_endpoint:
                    "https://login.microsoftonline.com/tenant/oauth2/v2.0/authorize".into(),
                token_endpoint: "https://login.microsoftonline.com/tenant/oauth2/v2.0/token".into(),
            }
        );
        assert!(
            locked(&seen)[0].starts_with("GET /.well-known/oauth-authorization-server "),
            "{}",
            locked(&seen)[0]
        );

        // 2. Server returning 404 falls back to {base_url}/oidc/v1/{authorize,token}.
        let (url_404, _) = token_server(vec![(404, "not found")]).await;
        let fallback = discover_oidc_endpoints(&http, &url_404).await;
        assert_eq!(
            fallback,
            OidcEndpoints {
                authorization_endpoint: format!("{url_404}/oidc/v1/authorize"),
                token_endpoint: format!("{url_404}/oidc/v1/token"),
            }
        );
    }
}

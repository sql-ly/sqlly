//! Google sign-in for BigQuery.
//!
//! Four ways in: Application Default Credentials, a service-account key file,
//! either of them impersonating a service account, and a browser sign-in with
//! the customer's own OAuth client id (SQLLY has none).
//!
//! Google's credential files are read in place every time and never copied.
//! What SQLLY keeps goes to the OS credential store: the short-lived access
//! token, and the refresh token of a browser sign-in. One mint per identity
//! runs at a time; the others wait for its token.
//!
//! Only [`sign_in_with_browser`] opens a browser, and only a user action may
//! call it. Everything else answers "sign in again" instead.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, DisplayMessage, StudioError, StudioResult,
    WarehouseAuth, WarehouseSettings,
};
use sqlly_engines::bigquery::TokenSource;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::CloudToken;
use crate::security::authorize_url::{code_challenge_s256, generate_code_verifier, generate_state};

const SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
const DRIVE_READONLY_SCOPE: &str = "https://www.googleapis.com/auth/drive.readonly";
const BIGQUERY_AND_DRIVE_SCOPE: &str =
    "https://www.googleapis.com/auth/bigquery https://www.googleapis.com/auth/drive.readonly";
/// The IAM Credentials API accepts no BigQuery-scoped source token.
const IMPERSONATION_SOURCE_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

const KEYRING_SERVICE: &str = "SQLLY.bigquery";

/// A token is replaced this long before it ends, so it outlives the calls it
/// is handed to.
const REFRESH_EARLY: Duration = Duration::from_secs(5 * 60);

const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(5 * 60);

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_CALLBACK_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BigQueryAuthError {
    #[error("Sign in to Google in the browser to use this connection.")]
    SignInNeeded,
    #[error(
        "Browser sign-in needs an OAuth client id from your Google Cloud project. Enter one in the connection, or use Application Default Credentials."
    )]
    ClientIdMissing,
    #[error(
        "no Google Cloud credentials found; run `gcloud auth application-default login` and try again"
    )]
    NoDefaultCredentials,
    #[error(
        "Google asks you to sign in again. Run `gcloud auth application-default login` and try again."
    )]
    ReauthRequired,
    #[error(
        "Your Google Workspace administrator blocks this sign-in. Ask them to allow the OAuth client, or use Application Default Credentials."
    )]
    BlockedByAdministrator,
    #[error("Cannot use the Google credentials file {path}: {detail}")]
    CredentialsFile { path: String, detail: String },
    #[error("Google did not give SQLLY a token: {0}")]
    Refused(String),
    #[error("The browser sign-in was not finished in time.")]
    TimedOut,
}

impl BigQueryAuthError {
    pub fn message(&self) -> DisplayMessage {
        let key = match self {
            Self::SignInNeeded => "services.cloud_auth.errors.bigquery_sign_in_needed",
            Self::ClientIdMissing => "services.cloud_auth.errors.bigquery_client_id",
            Self::NoDefaultCredentials => "services.cloud_auth.errors.gcp_no_credentials",
            Self::ReauthRequired => "services.cloud_auth.errors.bigquery_reauth",
            Self::BlockedByAdministrator => "services.cloud_auth.errors.bigquery_admin_policy",
            Self::CredentialsFile { .. } => "services.cloud_auth.errors.bigquery_credentials_file",
            Self::Refused(_) => "services.cloud_auth.errors.bigquery_refused",
            Self::TimedOut => "services.cloud_auth.errors.bigquery_sign_in_timeout",
        };
        let message = DisplayMessage::new(key, self.to_string());
        match self {
            Self::CredentialsFile { path, detail } => message
                .with_arg("path", path.as_str())
                .with_arg("detail", detail.as_str()),
            Self::Refused(detail) => message.with_arg("detail", detail.as_str()),
            _ => message,
        }
    }

    pub fn into_studio(self) -> StudioError {
        StudioError::AuthenticationMessage(self.message())
    }
}

type Result<T> = std::result::Result<T, BigQueryAuthError>;

/// The profile's token, or `None` when the profile does not sign in to
/// BigQuery through this module. Never opens a browser.
pub async fn token_for_profile(profile: &ConnectionProfile) -> Result<Option<CloudToken>> {
    Auth::shared().token(profile, None, None).await
}

/// Like [`token_for_profile`], optionally impersonating a service account when
/// the profile uses [`WarehouseAuth::BrowserOAuth`].
pub async fn token_for_profile_impersonating(
    profile: &ConnectionProfile,
    impersonate: Option<&str>,
) -> Result<Option<CloudToken>> {
    Auth::shared().token(profile, None, impersonate).await
}

/// A token to use instead of `rejected`, which the server answered 401 to.
pub async fn refresh_after_rejection(
    profile: &ConnectionProfile,
    rejected: &str,
) -> Result<Option<CloudToken>> {
    Auth::shared().token(profile, Some(rejected), None).await
}

/// Like [`refresh_after_rejection`], with an optional service-account
/// impersonation target for [`WarehouseAuth::BrowserOAuth`].
pub async fn refresh_after_rejection_impersonating(
    profile: &ConnectionProfile,
    rejected: &str,
    impersonate: Option<&str>,
) -> Result<Option<CloudToken>> {
    Auth::shared()
        .token(profile, Some(rejected), impersonate)
        .await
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
/// `open_url` opens the address it is given.
pub async fn sign_in_with_browser(
    profile: &ConnectionProfile,
    open_url: impl FnOnce(&str) -> std::result::Result<(), String> + Send,
    pages: SignInPages,
) -> Result<CloudToken> {
    Auth::shared().sign_in(profile, None, open_url, pages).await
}

/// Like [`sign_in_with_browser`], optionally impersonating a service account
/// with the resulting browser OAuth credentials.
pub async fn sign_in_with_browser_impersonating(
    profile: &ConnectionProfile,
    impersonate: Option<&str>,
    open_url: impl FnOnce(&str) -> std::result::Result<(), String> + Send,
    pages: SignInPages,
) -> Result<CloudToken> {
    Auth::shared()
        .sign_in(profile, impersonate, open_url, pages)
        .await
}

/// Delete what SQLLY keeps for the profile's sign-in.
pub async fn forget(profile: &ConnectionProfile) -> Result<()> {
    Auth::shared().forget(profile, None).await
}

/// Gives a running query a new token when its own expires.
pub struct ProfileTokenSource {
    profile: ConnectionProfile,
    impersonate: Option<String>,
}

impl ProfileTokenSource {
    pub fn new(profile: ConnectionProfile) -> Self {
        let impersonate = match &profile.authentication {
            AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth { impersonate, .. }) => {
                impersonate
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }
            _ => None,
        };
        Self {
            profile,
            impersonate,
        }
    }

    /// Impersonate a service account when refreshing a browser OAuth sign-in.
    pub fn with_impersonate(mut self, impersonate: Option<String>) -> Self {
        self.impersonate = impersonate;
        self
    }
}

#[async_trait]
impl TokenSource for ProfileTokenSource {
    async fn refresh(&self, rejected: &str) -> StudioResult<String> {
        refresh_after_rejection_impersonating(&self.profile, rejected, self.impersonate.as_deref())
            .await
            .map_err(BigQueryAuthError::into_studio)?
            .map(|token| token.value)
            .ok_or_else(|| BigQueryAuthError::SignInNeeded.into_studio())
    }
}

// ---------------------------------------------------------------------------
// Where tokens are kept
// ---------------------------------------------------------------------------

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
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| BigQueryAuthError::Refused(error.to_string()))
}

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

/// Holds secrets: deliberately without `Debug`.
enum Credential {
    RefreshToken {
        client_id: String,
        client_secret: String,
        refresh_token: String,
        token_url: String,
        /// Workforce sign-ins authenticate the client in a header.
        basic_auth: bool,
    },
    ServiceAccount {
        email: String,
        key_id: String,
        private_key: String,
        token_url: String,
    },
}

struct Impersonation {
    email: String,
    delegates: Vec<String>,
}

struct Plan {
    credential: Credential,
    impersonate: Option<Impersonation>,
    include_drive_scope: bool,
}

fn include_drive_scope(profile: &ConnectionProfile) -> bool {
    matches!(
        &profile.warehouse,
        Some(WarehouseSettings::BigQuery(settings)) if settings.include_drive_scope
    )
}

fn requested_scope_string(include_drive: bool) -> &'static str {
    if include_drive {
        BIGQUERY_AND_DRIVE_SCOPE
    } else {
        SCOPE
    }
}

fn requested_scopes(include_drive: bool) -> Vec<&'static str> {
    if include_drive {
        vec![SCOPE, DRIVE_READONLY_SCOPE]
    } else {
        vec![SCOPE]
    }
}

#[derive(Clone)]
struct Endpoints {
    authorize: String,
    token: String,
    iam: String,
    /// Scripted test servers only.
    loopback: bool,
}

impl Endpoints {
    fn google() -> Self {
        Self {
            authorize: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token: "https://oauth2.googleapis.com/token".to_string(),
            iam: "https://iamcredentials.googleapis.com".to_string(),
            loopback: false,
        }
    }

    /// A credentials file names where its secrets are sent. Only Google's own
    /// API hosts are believed.
    fn accepts(&self, address: &str) -> bool {
        let Ok(url) = url::Url::parse(address) else {
            return false;
        };
        if self.loopback && url.host_str() == Some("127.0.0.1") {
            return true;
        }
        url.scheme() == "https"
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url
                .host_str()
                .is_some_and(|host| host.ends_with(".googleapis.com"))
    }
}

fn text(value: &Value, name: &str) -> Option<String> {
    value[name]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// Read a Google credentials file. The error is a reason without content.
fn parse_credentials(file: &Value, endpoints: &Endpoints) -> std::result::Result<Plan, String> {
    let need = |name: &str| text(file, name).ok_or_else(|| format!("it has no {name}"));
    let trusted = |address: String| {
        if endpoints.accepts(&address) {
            Ok(address)
        } else {
            Err("its token address is not a Google API host".to_string())
        }
    };
    let credential = match file["type"].as_str() {
        Some("authorized_user") => Credential::RefreshToken {
            client_id: need("client_id")?,
            client_secret: need("client_secret")?,
            refresh_token: need("refresh_token")?,
            token_url: endpoints.token.clone(),
            basic_auth: false,
        },
        Some("external_account_authorized_user") => Credential::RefreshToken {
            client_id: need("client_id")?,
            client_secret: need("client_secret")?,
            refresh_token: need("refresh_token")?,
            token_url: trusted(need("token_url")?)?,
            basic_auth: true,
        },
        Some("service_account") => Credential::ServiceAccount {
            email: need("client_email")?,
            key_id: text(file, "private_key_id").unwrap_or_default(),
            private_key: need("private_key")?,
            token_url: trusted(text(file, "token_uri").unwrap_or_else(|| endpoints.token.clone()))?,
        },
        Some("impersonated_service_account") => {
            let source = &file["source_credentials"];
            if source["type"].as_str() == Some("impersonated_service_account") {
                return Err("its source credentials impersonate an account too".to_string());
            }
            let mut plan = parse_credentials(source, endpoints)?;
            let address = need("service_account_impersonation_url")?;
            let email = address
                .rsplit_once("/serviceAccounts/")
                .and_then(|(_, rest)| rest.strip_suffix(":generateAccessToken"))
                .ok_or("its impersonation address is not understood")?;
            plan.impersonate = Some(Impersonation {
                email: email.to_string(),
                delegates: file["delegates"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
            });
            return Ok(plan);
        }
        Some(other) => return Err(format!("SQLLY cannot sign in with type {other}")),
        None => return Err("it is not a Google credentials file".to_string()),
    };
    Ok(Plan {
        credential,
        impersonate: None,
        include_drive_scope: false,
    })
}

/// Where Application Default Credentials live, in Google's order. The
/// metadata server is left out: a desktop has none.
fn default_credentials_path(
    variable: impl Fn(&str) -> Option<String>,
    home: Option<PathBuf>,
) -> Option<PathBuf> {
    const FILE: &str = "application_default_credentials.json";
    let set = |name: &str| variable(name).filter(|value| !value.trim().is_empty());
    if let Some(path) = set("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(PathBuf::from(path));
    }
    if let Some(folder) = set("CLOUDSDK_CONFIG") {
        return Some(Path::new(&folder).join(FILE));
    }
    if cfg!(windows) {
        return Some(Path::new(&set("APPDATA")?).join("gcloud").join(FILE));
    }
    Some(home?.join(".config").join("gcloud").join(FILE))
}

/// What identifies a sign-in, and the file behind it if there is one.
struct Identity {
    /// Names the stored tokens. A digest, so the store's entry names say
    /// nothing about the account.
    key: String,
    source: Source,
    impersonate: Option<String>,
    include_drive_scope: bool,
}

enum Source {
    File { path: PathBuf, content: Value },
    Browser { client_id: String },
}

fn digest(parts: &[&[u8]]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part);
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

async fn identity(
    profile: &ConnectionProfile,
    browser_impersonate: Option<&str>,
) -> Result<Option<Identity>> {
    if profile.database_type != DatabaseType::BigQuery {
        return Ok(None);
    }
    let AuthenticationType::Warehouse(auth) = &profile.authentication else {
        return Ok(None);
    };
    let drive = include_drive_scope(profile);
    let (path, impersonate, default) = match auth {
        WarehouseAuth::GoogleDefault { impersonate } => {
            let path = default_credentials_path(|name| std::env::var(name).ok(), dirs::home_dir())
                .ok_or(BigQueryAuthError::NoDefaultCredentials)?;
            (path, impersonate.clone(), true)
        }
        WarehouseAuth::GoogleServiceAccountFile { path, impersonate } => {
            (path.clone(), impersonate.clone(), false)
        }
        WarehouseAuth::BrowserOAuth {
            client_id,
            impersonate: profile_impersonate,
            ..
        } => {
            let client_id = client_id.trim().to_string();
            if client_id.is_empty() {
                return Err(BigQueryAuthError::ClientIdMissing);
            }
            let impersonate = browser_impersonate
                .or(profile_impersonate.as_deref())
                .map(|email| email.trim().to_string())
                .filter(|email| !email.is_empty());
            // Two connections may sign in as different people with one
            // client id, so the connection is part of the identity.
            let connection = format!("{:?}", profile.id);
            let mut key_parts: Vec<&[u8]> =
                vec![b"browser", client_id.as_bytes(), connection.as_bytes()];
            if let Some(target) = impersonate.as_deref() {
                key_parts.push(b"impersonate");
                key_parts.push(target.as_bytes());
            }
            if drive {
                key_parts.push(b"drive");
            }
            return Ok(Some(Identity {
                key: digest(&key_parts),
                source: Source::Browser { client_id },
                impersonate,
                include_drive_scope: drive,
            }));
        }
        _ => return Ok(None),
    };
    let impersonate = impersonate
        .map(|email| email.trim().to_string())
        .filter(|email| !email.is_empty());
    let shown = path.display().to_string();
    let file = path.clone();
    let bytes = blocking(move || std::fs::read(file))
        .await?
        .map_err(|error| {
            if default && error.kind() == std::io::ErrorKind::NotFound {
                BigQueryAuthError::NoDefaultCredentials
            } else {
                BigQueryAuthError::CredentialsFile {
                    path: shown.clone(),
                    detail: error.to_string(),
                }
            }
        })?;
    let content =
        serde_json::from_slice(&bytes).map_err(|_| BigQueryAuthError::CredentialsFile {
            path: shown,
            detail: "it is not JSON".to_string(),
        })?;
    // The content is part of the key, so a new login is used at once.
    let mut key_parts: Vec<&[u8]> = vec![
        b"file",
        &bytes,
        impersonate.as_deref().unwrap_or_default().as_bytes(),
    ];
    if drive {
        key_parts.push(b"drive");
    }
    Ok(Some(Identity {
        key: digest(&key_parts),
        source: Source::File { path, content },
        impersonate,
        include_drive_scope: drive,
    }))
}

// ---------------------------------------------------------------------------
// Minting
// ---------------------------------------------------------------------------

type Slot = Arc<tokio::sync::Mutex<Option<CloudToken>>>;

struct Auth {
    http: std::result::Result<reqwest::Client, String>,
    endpoints: Endpoints,
    store: Arc<dyn TokenStore>,
    /// One slot per identity; holding it is what makes a mint single-flight.
    slots: Mutex<HashMap<String, Slot>>,
}

fn unix_seconds(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn encode_stored(token: &CloudToken) -> String {
    json!({ "token": token.value, "expires": unix_seconds(token.expires_at) }).to_string()
}

fn decode_stored(stored: &str) -> Option<CloudToken> {
    let stored: Value = serde_json::from_str(stored).ok()?;
    Some(CloudToken {
        value: text(&stored, "token")?,
        expires_at: UNIX_EPOCH.checked_add(Duration::from_secs(stored["expires"].as_u64()?))?,
    })
}

fn access_entry(key: &str) -> String {
    format!("{key}.access")
}

fn refresh_entry(key: &str) -> String {
    format!("{key}.refresh")
}

impl Auth {
    fn new(endpoints: Endpoints, store: Arc<dyn TokenStore>) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut builder = reqwest::Client::builder()
            .timeout(HTTP_TIMEOUT)
            // A redirect would carry the secret to another host.
            .redirect(reqwest::redirect::Policy::none());
        if endpoints.loopback {
            builder = builder.no_proxy();
        }
        Self {
            http: builder.build().map_err(|error| error.to_string()),
            endpoints,
            store,
            slots: Mutex::default(),
        }
    }

    fn shared() -> &'static Self {
        static SHARED: OnceLock<Auth> = OnceLock::new();
        SHARED.get_or_init(|| Self::new(Endpoints::google(), Arc::new(OsKeyring)))
    }

    fn slot(&self, key: &str) -> Slot {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(key.to_string())
            .or_default()
            .clone()
    }

    async fn read(&self, name: String) -> Result<Option<String>> {
        let store = self.store.clone();
        blocking(move || store.get(&name)).await
    }

    async fn write(&self, name: String, value: String) -> Result<std::result::Result<(), String>> {
        let store = self.store.clone();
        blocking(move || store.set(&name, &value)).await
    }

    /// Keep an access token for the next start. Failing costs one request
    /// later, so it is not an error.
    async fn keep_access(&self, key: &str, token: &CloudToken) {
        if let Ok(Err(error)) = self.write(access_entry(key), encode_stored(token)).await {
            tracing::debug!("the BigQuery access token was not stored: {error}");
        }
    }

    async fn token(
        &self,
        profile: &ConnectionProfile,
        rejected: Option<&str>,
        browser_impersonate: Option<&str>,
    ) -> Result<Option<CloudToken>> {
        let Some(identity) = identity(profile, browser_impersonate).await? else {
            return Ok(None);
        };
        let usable = |token: &CloudToken| {
            token.is_fresh(REFRESH_EARLY) && rejected != Some(token.value.as_str())
        };
        let slot = self.slot(&identity.key);
        let mut held = slot.lock().await;
        if let Some(token) = held.as_ref().filter(|token| usable(token)) {
            return Ok(Some(token.clone()));
        }
        if held.is_none()
            && let Some(stored) = self.read(access_entry(&identity.key)).await?
            && let Some(token) = decode_stored(&stored).filter(usable)
        {
            *held = Some(token.clone());
            return Ok(Some(token));
        }
        let browser = matches!(identity.source, Source::Browser { .. });
        let plan = self.plan(profile, &identity).await?;
        let token = match self.mint(&plan).await {
            Ok(token) => token,
            Err(BigQueryAuthError::ReauthRequired) if browser => {
                // Google will not take this refresh token again.
                self.drop_stored(&identity.key).await?;
                *held = None;
                return Err(BigQueryAuthError::SignInNeeded);
            }
            Err(error) => return Err(error),
        };
        self.keep_access(&identity.key, &token).await;
        *held = Some(token.clone());
        Ok(Some(token))
    }

    async fn plan(&self, profile: &ConnectionProfile, identity: &Identity) -> Result<Plan> {
        match &identity.source {
            Source::Browser { client_id } => {
                let refresh_token = self
                    .read(refresh_entry(&identity.key))
                    .await?
                    .ok_or(BigQueryAuthError::SignInNeeded)?;
                Ok(Plan {
                    credential: Credential::RefreshToken {
                        client_id: client_id.clone(),
                        client_secret: client_secret(profile).await?,
                        refresh_token,
                        token_url: self.endpoints.token.clone(),
                        basic_auth: false,
                    },
                    impersonate: identity.impersonate.as_ref().map(|email| Impersonation {
                        email: email.clone(),
                        delegates: Vec::new(),
                    }),
                    include_drive_scope: identity.include_drive_scope,
                })
            }
            Source::File { path, content } => {
                let mut plan = parse_credentials(content, &self.endpoints).map_err(|detail| {
                    BigQueryAuthError::CredentialsFile {
                        path: path.display().to_string(),
                        detail,
                    }
                })?;
                plan.include_drive_scope = identity.include_drive_scope;
                if let Some(email) = &identity.impersonate {
                    // An account the file impersonates becomes a step on the
                    // way to the one the connection names.
                    let delegates = plan.impersonate.take().map_or_else(Vec::new, |step| {
                        let mut delegates = step.delegates;
                        delegates.push(step.email);
                        delegates
                    });
                    plan.impersonate = Some(Impersonation {
                        email: email.clone(),
                        delegates,
                    });
                }
                Ok(plan)
            }
        }
    }

    async fn mint(&self, plan: &Plan) -> Result<CloudToken> {
        let scope = if plan.impersonate.is_some() {
            IMPERSONATION_SOURCE_SCOPE
        } else {
            requested_scope_string(plan.include_drive_scope)
        };
        let source = match &plan.credential {
            Credential::RefreshToken {
                client_id,
                client_secret,
                refresh_token,
                token_url,
                basic_auth,
            } => {
                let mut form = vec![
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token.as_str()),
                ];
                let mut authorization = None;
                if *basic_auth {
                    authorization = Some(format!(
                        "Basic {}",
                        STANDARD.encode(format!("{client_id}:{client_secret}"))
                    ));
                } else {
                    form.push(("client_id", client_id.as_str()));
                    if !client_secret.is_empty() {
                        form.push(("client_secret", client_secret.as_str()));
                    }
                }
                self.request_token(token_url, &form, authorization).await?
            }
            Credential::ServiceAccount {
                email,
                key_id,
                private_key,
                token_url,
            } => {
                let assertion = signed_assertion(
                    email,
                    key_id,
                    private_key,
                    token_url,
                    scope,
                    unix_seconds(SystemTime::now()),
                )?;
                let form = [
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    ("assertion", assertion.as_str()),
                ];
                self.request_token(token_url, &form, None).await?
            }
        };
        let token = access_token(&source)?;
        match &plan.impersonate {
            Some(target) => {
                self.impersonate(&token.value, target, plan.include_drive_scope)
                    .await
            }
            None => Ok(token),
        }
    }

    async fn request_token(
        &self,
        address: &str,
        form: &[(&str, &str)],
        authorization: Option<String>,
    ) -> Result<Value> {
        let body = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(form)
            .finish();
        let mut request = self
            .http()?
            .post(address)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body);
        if let Some(authorization) = authorization {
            request = request.header("Authorization", authorization);
        }
        exchange(request).await
    }

    async fn impersonate(
        &self,
        source: &str,
        target: &Impersonation,
        include_drive: bool,
    ) -> Result<CloudToken> {
        let valid = |email: &str| {
            email.contains('@')
                && email
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'.' | b'-' | b'_'))
        };
        if !valid(&target.email) {
            return Err(BigQueryAuthError::Refused(format!(
                "{} is not a service account address",
                target.email
            )));
        }
        let delegates: Vec<String> = target
            .delegates
            .iter()
            .map(|delegate| {
                if delegate.starts_with("projects/") {
                    delegate.clone()
                } else {
                    format!("projects/-/serviceAccounts/{delegate}")
                }
            })
            .collect();
        let scopes = requested_scopes(include_drive);
        let request = self
            .http()?
            .post(format!(
                "{}/v1/projects/-/serviceAccounts/{}:generateAccessToken",
                self.endpoints.iam, target.email
            ))
            .bearer_auth(source)
            .json(&json!({ "scope": scopes, "lifetime": "3600s", "delegates": delegates }));
        let answer = exchange(request).await?;
        let value = text(&answer, "accessToken");
        let expires = text(&answer, "expireTime")
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(&at).ok())
            .and_then(|at| u64::try_from(at.timestamp()).ok());
        match (value, expires) {
            (Some(value), Some(expires)) => Ok(CloudToken {
                value,
                expires_at: UNIX_EPOCH + Duration::from_secs(expires),
            }),
            _ => Err(BigQueryAuthError::Refused(
                "the answer to the impersonation request has no token".to_string(),
            )),
        }
    }

    fn http(&self) -> Result<&reqwest::Client> {
        self.http
            .as_ref()
            .map_err(|error| BigQueryAuthError::Refused(error.clone()))
    }

    async fn drop_stored(&self, key: &str) -> Result<()> {
        let store = self.store.clone();
        let names = [access_entry(key), refresh_entry(key)];
        blocking(move || names.iter().for_each(|name| store.delete(name))).await
    }

    async fn forget(
        &self,
        profile: &ConnectionProfile,
        browser_impersonate: Option<&str>,
    ) -> Result<()> {
        if let Some(identity) = identity(profile, browser_impersonate).await? {
            let slot = self.slot(&identity.key);
            let mut held = slot.lock().await;
            *held = None;
            self.drop_stored(&identity.key).await?;
        }
        Ok(())
    }

    async fn sign_in(
        &self,
        profile: &ConnectionProfile,
        browser_impersonate: Option<&str>,
        open_url: impl FnOnce(&str) -> std::result::Result<(), String> + Send,
        pages: SignInPages,
    ) -> Result<CloudToken> {
        let refused = |detail: String| BigQueryAuthError::Refused(detail);
        let AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth { redirect_port, .. }) =
            &profile.authentication
        else {
            return Err(refused(
                "this connection does not use browser sign-in".to_string(),
            ));
        };
        let Some(Identity {
            key,
            source: Source::Browser { client_id },
            impersonate,
            include_drive_scope: drive,
        }) = identity(profile, browser_impersonate).await?
        else {
            return Err(BigQueryAuthError::ClientIdMissing);
        };
        let secret = client_secret(profile).await?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", redirect_port.unwrap_or(0)))
            .await
            .map_err(|e| refused(format!("cannot listen for the browser's answer: {e}")))?;
        let port = listener
            .local_addr()
            .map_err(|e| refused(e.to_string()))?
            .port();
        let redirect = format!("http://127.0.0.1:{port}");
        let state = generate_state();
        let verifier = generate_code_verifier();
        let auth_scope = if impersonate.is_some() {
            IMPERSONATION_SOURCE_SCOPE
        } else {
            requested_scope_string(drive)
        };
        let address = url::Url::parse_with_params(
            &self.endpoints.authorize,
            [
                ("client_id", client_id.as_str()),
                ("redirect_uri", redirect.as_str()),
                ("response_type", "code"),
                ("scope", auth_scope),
                ("state", state.as_str()),
                ("code_challenge", code_challenge_s256(&verifier).as_str()),
                ("code_challenge_method", "S256"),
                ("access_type", "offline"),
            ],
        )
        .map_err(|e| refused(e.to_string()))?;
        open_url(address.as_str()).map_err(refused)?;
        let code = tokio::time::timeout(SIGN_IN_TIMEOUT, wait_for_code(listener, state, pages))
            .await
            .map_err(|_| BigQueryAuthError::TimedOut)??;

        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("code_verifier", verifier.as_str()),
            ("client_id", client_id.as_str()),
            ("redirect_uri", redirect.as_str()),
        ];
        if !secret.is_empty() {
            form.push(("client_secret", secret.as_str()));
        }
        let answer = self
            .request_token(&self.endpoints.token, &form, None)
            .await?;
        let source_token = access_token(&answer)?;
        let token = match &impersonate {
            Some(email) => {
                self.impersonate(
                    &source_token.value,
                    &Impersonation {
                        email: email.clone(),
                        delegates: Vec::new(),
                    },
                    drive,
                )
                .await?
            }
            None => source_token,
        };
        let slot = self.slot(&key);
        let mut held = slot.lock().await;
        if let Some(refresh) = text(&answer, "refresh_token") {
            self.write(refresh_entry(&key), refresh)
                .await?
                .map_err(|e| refused(format!("the sign-in could not be stored: {e}")))?;
        }
        self.keep_access(&key, &token).await;
        *held = Some(token.clone());
        Ok(token)
    }
}

/// The customer's client secret; desktop clients may have none.
async fn client_secret(profile: &ConnectionProfile) -> Result<String> {
    let AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
        client_secret_ref, ..
    }) = &profile.authentication
    else {
        return Ok(String::new());
    };
    if client_secret_ref.is_empty_in_memory() {
        return Ok(String::new());
    }
    let secret = client_secret_ref.clone();
    blocking(move || secret.resolve())
        .await?
        .map_err(|error| BigQueryAuthError::Refused(error.to_string()))
}

fn access_token(answer: &Value) -> Result<CloudToken> {
    let value = text(answer, "access_token")
        .ok_or_else(|| BigQueryAuthError::Refused("the answer has no token".to_string()))?;
    // Without a lifetime the token is used once and not trusted later.
    let lifetime = answer["expires_in"].as_u64().unwrap_or(0);
    Ok(CloudToken {
        value,
        expires_at: SystemTime::now() + Duration::from_secs(lifetime.min(24 * 60 * 60)),
    })
}

/// Send and read one JSON answer. Errors carry Google's words, never the
/// request's.
async fn exchange(request: reqwest::RequestBuilder) -> Result<Value> {
    let transport =
        |error: reqwest::Error| BigQueryAuthError::Refused(error.without_url().to_string());
    let mut response = request.send().await.map_err(transport)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > MAX_REPLY_BYTES {
            return Err(BigQueryAuthError::Refused(
                "the answer is too large".to_string(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    let answer: Option<Value> = serde_json::from_slice(&body).ok();
    if status.is_success() {
        return answer.ok_or_else(|| {
            BigQueryAuthError::Refused("the answer is not complete JSON".to_string())
        });
    }
    Err(refusal(status.as_u16(), &answer.unwrap_or(Value::Null)))
}

fn refusal(status: u16, answer: &Value) -> BigQueryAuthError {
    let code = answer["error"].as_str().unwrap_or_default();
    match code {
        // Expired, revoked, or the administrator asks for a new sign-in
        // (`invalid_rapt`, `rapt_required`).
        "invalid_grant" => return BigQueryAuthError::ReauthRequired,
        "admin_policy_enforced" => return BigQueryAuthError::BlockedByAdministrator,
        _ => {}
    }
    let detail = text(answer, "error_description")
        .or_else(|| text(&answer["error"], "message"))
        .or_else(|| (!code.is_empty()).then(|| code.to_string()))
        .unwrap_or_else(|| format!("HTTP {status}"));
    BigQueryAuthError::Refused(detail)
}

/// The RS256 assertion a service account trades for a token.
fn signed_assertion(
    email: &str,
    key_id: &str,
    private_key: &str,
    audience: &str,
    scope: &str,
    now: u64,
) -> Result<String> {
    use rustls::pki_types::{PrivateKeyDer, pem::PemObject};
    let unusable = || BigQueryAuthError::Refused("the private key cannot be used".to_string());
    let mut header = json!({ "alg": "RS256", "typ": "JWT" });
    if !key_id.is_empty() {
        header["kid"] = json!(key_id);
    }
    let claims = json!({
        "iss": email, "scope": scope, "aud": audience, "iat": now, "exp": now + 3600,
    });
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let key = PrivateKeyDer::from_pem_slice(private_key.as_bytes()).map_err(|_| unusable())?;
    let signature = rustls::crypto::ring::sign::any_supported_type(&key)
        .map_err(|_| unusable())?
        .choose_scheme(&[rustls::SignatureScheme::RSA_PKCS1_SHA256])
        .ok_or_else(unusable)?
        .sign(signed.as_bytes())
        .map_err(|_| unusable())?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

// ---------------------------------------------------------------------------
// The browser's answer
// ---------------------------------------------------------------------------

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
                while !connections.is_empty() {
                    let next = tokio::time::timeout(
                        Duration::from_millis(500),
                        connections.join_next(),
                    );
                    if next.await.is_err() {
                        break;
                    }
                }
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
    let mut chunk = [0u8; 2048];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut chunk).await {
            Ok(n) if n > 0 && request.len() + n <= MAX_CALLBACK_BYTES => {
                request.extend_from_slice(&chunk[..n]);
            }
            _ => return,
        }
    }
    let request = String::from_utf8_lossy(&request);
    let answer = callback_answer(request.lines().next().unwrap_or_default(), state);
    let (status, body) = match &answer {
        Some(Ok(_)) => ("200 OK", pages.done.as_str()),
        Some(Err(_)) => ("200 OK", pages.failed.as_str()),
        None => ("404 Not Found", ""),
    };
    if let Some(answer) = answer {
        let _ = answers.try_send(answer);
    }
    let reply = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(reply.as_bytes()).await;
    let _ = socket.shutdown().await;
}

/// The code or error in a redirect's request line; `None` when the request
/// is not the redirect for `state`.
fn callback_answer(request_line: &str, state: &str) -> Option<Result<String>> {
    let target = request_line.strip_prefix("GET ")?.split(' ').next()?;
    let address = url::Url::parse("http://127.0.0.1")
        .ok()?
        .join(target)
        .ok()?;
    let value = |name: &str| {
        address
            .query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    if value("state")? != state {
        return None;
    }
    if let Some(error) = value("error") {
        return Some(Err(refusal(0, &json!({ "error": error }))));
    }
    Some(
        value("code")
            .filter(|code| !code.is_empty())
            .ok_or_else(|| {
                BigQueryAuthError::Refused("the browser's answer has no code".to_string())
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct MemoryStore(Mutex<HashMap<String, String>>);

    impl TokenStore for MemoryStore {
        fn get(&self, name: &str) -> Option<String> {
            self.0.lock().unwrap().get(name).cloned()
        }

        fn set(&self, name: &str, value: &str) -> std::result::Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .insert(name.to_string(), value.to_string());
            Ok(())
        }

        fn delete(&self, name: &str) {
            self.0.lock().unwrap().remove(name);
        }
    }

    type Route = Arc<dyn Fn(&str, &str) -> (u16, String) + Send + Sync>;

    /// A scripted token server; the route gets the head and the body.
    async fn serve(
        route: impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    ) -> Endpoints {
        let route: Route = Arc::new(route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let route = route.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let (head, body) = loop {
                        let n = socket.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&request).into_owned();
                        let Some((head, body)) = text.split_once("\r\n\r\n") else {
                            continue;
                        };
                        let length: usize = head
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                            .unwrap_or(0);
                        if body.len() >= length {
                            break (head.to_string(), body.to_string());
                        }
                    };
                    let (status, answer) = route(&head, &body);
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        Endpoints {
            authorize: format!("{base}/auth"),
            token: format!("{base}/token"),
            iam: base,
            loopback: true,
        }
    }

    fn auth(endpoints: Endpoints) -> (Auth, Arc<MemoryStore>) {
        let store = Arc::new(MemoryStore::default());
        (Auth::new(endpoints, store.clone()), store)
    }

    fn profile(auth: WarehouseAuth) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "bq",
            "bigquery.googleapis.com",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::BigQuery;
        profile.authentication = AuthenticationType::Warehouse(auth);
        profile
    }

    fn browser_profile() -> ConnectionProfile {
        profile(WarehouseAuth::BrowserOAuth {
            client_id: "customer.apps.googleusercontent.com".into(),
            redirect_port: None,
            client_secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "shh".into(),
            },
            impersonate: None,
        })
    }

    fn file_profile(
        content: &Value,
        impersonate: Option<&str>,
    ) -> (ConnectionProfile, tempfile::NamedTempFile) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content.to_string()).unwrap();
        let profile = profile(WarehouseAuth::GoogleServiceAccountFile {
            path: file.path().to_path_buf(),
            impersonate: impersonate.map(str::to_string),
        });
        (profile, file)
    }

    fn user_file() -> Value {
        json!({ "type": "authorized_user", "client_id": "cid", "client_secret": "sec",
                "refresh_token": "r/1" })
    }

    fn granted(token: &str, lifetime: u64) -> (u16, String) {
        (
            200,
            json!({ "access_token": token, "expires_in": lifetime, "token_type": "Bearer" })
                .to_string(),
        )
    }

    #[tokio::test]
    async fn many_callers_share_one_refresh_and_the_token_is_kept() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let endpoints = serve(move |_, body| {
            assert!(body.contains("grant_type=refresh_token"), "{body}");
            assert!(body.contains("refresh_token=r%2F1"), "{body}");
            let n = counted.fetch_add(1, Ordering::SeqCst) + 1;
            granted(&format!("t{n}"), 3600)
        })
        .await;
        let (auth, store) = auth(endpoints.clone());
        let (profile, _file) = file_profile(&user_file(), None);
        let (a, b, c) = tokio::join!(
            auth.token(&profile, None, None),
            auth.token(&profile, None, None),
            auth.token(&profile, None, None)
        );
        for token in [a, b, c] {
            assert_eq!(token.unwrap().unwrap().value, "t1");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The next start finds it in the credential store.
        let restarted = Auth::new(endpoints, store);
        let token = restarted
            .token(&profile, None, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(token.value, "t1");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A rejected token is replaced, once for everyone who held it.
        for _ in 0..2 {
            let token = restarted.token(&profile, Some("t1"), None).await.unwrap();
            assert_eq!(token.unwrap().value, "t2");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_token_about_to_expire_is_not_handed_out_twice() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let (auth, _) = auth(
            serve(move |_, _| {
                counted.fetch_add(1, Ordering::SeqCst);
                granted("short", 60)
            })
            .await,
        );
        let (profile, _file) = file_profile(&user_file(), None);
        auth.token(&profile, None, None).await.unwrap();
        auth.token(&profile, None, None).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn refusals_are_explained_without_secrets() {
        for (status, body, expected) in [
            (
                400,
                r#"{"error":"invalid_grant","error_subtype":"invalid_rapt"}"#,
                BigQueryAuthError::ReauthRequired,
            ),
            (
                400,
                r#"{"error":"admin_policy_enforced"}"#,
                BigQueryAuthError::BlockedByAdministrator,
            ),
            (
                401,
                r#"{"error":"invalid_client","error_description":"Unknown client"}"#,
                BigQueryAuthError::Refused("Unknown client".into()),
            ),
            (502, "<html>", BigQueryAuthError::Refused("HTTP 502".into())),
            (
                200,
                r#"{"access_tok"#,
                BigQueryAuthError::Refused("the answer is not complete JSON".into()),
            ),
            (
                200,
                "{}",
                BigQueryAuthError::Refused("the answer has no token".into()),
            ),
        ] {
            let (auth, _) = auth(serve(move |_, _| (status, body.to_string())).await);
            let (profile, _file) = file_profile(&user_file(), None);
            let error = auth.token(&profile, None, None).await.unwrap_err();
            assert_eq!(error, expected);
            assert!(!error.to_string().contains("r/1"));
        }
    }

    #[tokio::test]
    async fn a_service_account_signs_and_impersonates() {
        let pem = std::fs::read_to_string(format!(
            "{}/../../vendor/tiberius/docker/certs/server.pem",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let endpoints = serve(|head, body| {
            if head.starts_with("POST /token") {
                assert!(body.contains("jwt-bearer"), "{body}");
                let assertion = body.split("assertion=").nth(1).unwrap();
                let parts: Vec<&str> = assertion.split('.').collect();
                assert_eq!(parts.len(), 3);
                let claims: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
                assert_eq!(claims["iss"], "robot@p.iam.gserviceaccount.com");
                assert_eq!(claims["scope"], IMPERSONATION_SOURCE_SCOPE);
                return granted("source", 3600);
            }
            assert!(
                head.starts_with(
                    "POST /v1/projects/-/serviceAccounts/target@p.iam.gserviceaccount.com:generateAccessToken"
                ),
                "{head}"
            );
            assert!(head.to_ascii_lowercase().contains("bearer source"));
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["scope"], json!([SCOPE]));
            (
                200,
                json!({ "accessToken": "target", "expireTime": "2099-01-01T00:00:00Z" })
                    .to_string(),
            )
        })
        .await;
        let file = json!({
            "type": "service_account", "client_email": "robot@p.iam.gserviceaccount.com",
            "private_key_id": "k1", "private_key": pem, "token_uri": endpoints.token,
        });
        let (auth, _) = auth(endpoints);
        let (profile, _file) = file_profile(&file, Some("target@p.iam.gserviceaccount.com"));
        let token = auth.token(&profile, None, None).await.unwrap().unwrap();
        assert_eq!(token.value, "target");
    }

    #[test]
    fn a_credentials_file_cannot_send_its_secret_elsewhere() {
        let google = Endpoints::google();
        assert!(google.accepts("https://oauth2.googleapis.com/token"));
        assert!(google.accepts("https://sts.googleapis.com/v1/oauthtoken"));
        for address in [
            "http://oauth2.googleapis.com/token",
            "https://oauth2.googleapis.com.example.net/token",
            "https://googleapis.com@example.net/token",
            "https://user@oauth2.googleapis.com/token",
            "https://evilgoogleapis.com/token",
            "https://oauth2.googleapis.com:8443/token",
            "http://127.0.0.1/token",
            "",
        ] {
            assert!(!google.accepts(address), "{address}");
        }
        let file = json!({ "type": "service_account", "client_email": "a@b", "private_key": "k",
                           "token_uri": "https://example.net/token" });
        assert!(parse_credentials(&file, &google).is_err());
        for kind in ["external_account", "gdch_service_account"] {
            let Err(reason) = parse_credentials(&json!({ "type": kind }), &google) else {
                panic!("{kind} must be refused");
            };
            assert!(reason.contains(kind));
        }
    }

    #[test]
    fn impersonated_files_name_their_target() {
        let file = json!({
            "type": "impersonated_service_account",
            "service_account_impersonation_url": "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/t@p.iam.gserviceaccount.com:generateAccessToken",
            "source_credentials": user_file(),
        });
        let plan = parse_credentials(&file, &Endpoints::google()).ok().unwrap();
        assert_eq!(
            plan.impersonate.unwrap().email,
            "t@p.iam.gserviceaccount.com"
        );
    }

    #[test]
    fn default_credentials_are_looked_up_in_googles_order() {
        let find = |set: &[(&str, &str)]| {
            let set: HashMap<String, String> = set
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            default_credentials_path(|name| set.get(name).cloned(), Some(PathBuf::from("home")))
        };
        assert_eq!(
            find(&[
                ("GOOGLE_APPLICATION_CREDENTIALS", "key.json"),
                ("CLOUDSDK_CONFIG", "sdk")
            ]),
            Some(PathBuf::from("key.json"))
        );
        assert_eq!(
            find(&[("CLOUDSDK_CONFIG", "sdk"), ("APPDATA", "roaming")]),
            Some(Path::new("sdk").join("application_default_credentials.json"))
        );
        assert!(find(&[("APPDATA", "roaming")]).is_some());
    }

    #[tokio::test]
    async fn a_browser_sign_in_is_never_started_by_itself() {
        let (auth, _) = auth(serve(|_, _| panic!("nothing may be sent")).await);
        assert_eq!(
            auth.token(&browser_profile(), None, None)
                .await
                .unwrap_err(),
            BigQueryAuthError::SignInNeeded
        );
        let mut anonymous = browser_profile();
        anonymous.authentication = AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
            client_id: " ".into(),
            redirect_port: None,
            client_secret_ref: SecretRef::empty_in_memory(),
            impersonate: None,
        });
        assert_eq!(
            auth.token(&anonymous, None, None).await.unwrap_err(),
            BigQueryAuthError::ClientIdMissing
        );
    }

    #[tokio::test]
    async fn the_browser_flow_stores_a_sign_in_that_expires_cleanly() {
        let endpoints = serve(|_, body| {
            if body.contains("grant_type=authorization_code") {
                assert!(body.contains("code=c0de") && body.contains("code_verifier="));
                assert!(body.contains("client_secret=shh"));
                (
                    200,
                    json!({ "access_token": "first", "expires_in": 3600,
                            "refresh_token": "keep" })
                    .to_string(),
                )
            } else {
                (400, r#"{"error":"invalid_grant"}"#.to_string())
            }
        })
        .await;
        let (auth, store) = auth(endpoints);
        let profile = browser_profile();
        let token = auth
            .sign_in(
                &profile,
                None,
                |address| {
                    let address = url::Url::parse(address).unwrap();
                    let values: HashMap<String, String> =
                        address.query_pairs().into_owned().collect();
                    assert_eq!(values["code_challenge_method"], "S256");
                    assert_eq!(values["scope"], SCOPE);
                    let host = values["redirect_uri"]
                        .strip_prefix("http://")
                        .unwrap()
                        .to_string();
                    let state = values["state"].clone();
                    tokio::spawn(async move {
                        // A spare connection, an icon and a forged answer
                        // must not end the wait.
                        let _idle = tokio::net::TcpStream::connect(&host).await.unwrap();
                        for path in [
                            "/favicon.ico".to_string(),
                            "/?code=evil&state=wrong".to_string(),
                            format!("/?state={state}&code=c0de"),
                        ] {
                            let mut socket = tokio::net::TcpStream::connect(&host).await.unwrap();
                            let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n");
                            socket.write_all(request.as_bytes()).await.unwrap();
                            let mut reply = String::new();
                            let _ = socket.read_to_string(&mut reply).await;
                        }
                    });
                    Ok(())
                },
                SignInPages::default(),
            )
            .await
            .unwrap();
        assert_eq!(token.value, "first");
        assert_eq!(store.0.lock().unwrap().len(), 2);

        // Google revoked it: the stored sign-in goes, and the user is asked.
        assert_eq!(
            auth.token(&profile, Some("first"), None).await.unwrap_err(),
            BigQueryAuthError::SignInNeeded
        );
        assert!(store.0.lock().unwrap().is_empty());
    }

    #[test]
    fn a_refused_browser_sign_in_is_reported() {
        assert_eq!(
            callback_answer("GET /?state=s&error=admin_policy_enforced HTTP/1.1", "s"),
            Some(Err(BigQueryAuthError::BlockedByAdministrator))
        );
        assert_eq!(
            callback_answer("GET /?error=access_denied&state=s HTTP/1.1", "s"),
            Some(Err(BigQueryAuthError::Refused("access_denied".into())))
        );
        assert_eq!(callback_answer("GET /?code=x HTTP/1.1", "s"), None);
        assert_eq!(callback_answer("POST /?code=x&state=s HTTP/1.1", "s"), None);
    }

    #[tokio::test]
    async fn other_sign_ins_are_left_to_their_own_modules() {
        let (auth, _) = auth(Endpoints::google());
        let mut other = browser_profile();
        other.database_type = DatabaseType::Snowflake;
        assert!(auth.token(&other, None, None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn include_drive_scope_requests_drive_readonly_on_sa_and_impersonation() {
        let pem = std::fs::read_to_string(format!(
            "{}/../../vendor/tiberius/docker/certs/server.pem",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap();
        let endpoints = serve(|head, body| {
            if head.starts_with("POST /token") {
                let assertion = body.split("assertion=").nth(1).unwrap();
                let parts: Vec<&str> = assertion.split('.').collect();
                let claims: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
                if claims["scope"] == BIGQUERY_AND_DRIVE_SCOPE {
                    return granted("sa-drive-token", 3600);
                }
                assert_eq!(claims["scope"], IMPERSONATION_SOURCE_SCOPE);
                return granted("source-for-impersonate", 3600);
            }
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["scope"], json!([SCOPE, DRIVE_READONLY_SCOPE]));
            (
                200,
                json!({ "accessToken": "impersonated-drive-token", "expireTime": "2099-01-01T00:00:00Z" })
                    .to_string(),
            )
        })
        .await;
        let file = json!({
            "type": "service_account", "client_email": "robot@p.iam.gserviceaccount.com",
            "private_key_id": "k1", "private_key": pem, "token_uri": endpoints.token,
        });
        let (auth, _) = auth(endpoints);

        // Direct SA with include_drive_scope = true
        let (mut sa_profile, _f1) = file_profile(&file, None);
        sa_profile.warehouse = Some(WarehouseSettings::BigQuery(sqlly_core::BigQuerySettings {
            include_drive_scope: true,
            ..Default::default()
        }));
        let token = auth.token(&sa_profile, None, None).await.unwrap().unwrap();
        assert_eq!(token.value, "sa-drive-token");

        // Impersonated SA with include_drive_scope = true
        let (mut imp_profile, _f2) = file_profile(&file, Some("target@p.iam.gserviceaccount.com"));
        imp_profile.warehouse = Some(WarehouseSettings::BigQuery(sqlly_core::BigQuerySettings {
            include_drive_scope: true,
            ..Default::default()
        }));
        let token = auth.token(&imp_profile, None, None).await.unwrap().unwrap();
        assert_eq!(token.value, "impersonated-drive-token");
    }

    #[tokio::test]
    async fn browser_oauth_supports_drive_scope_and_optional_impersonation() {
        let endpoints = serve(|head, body| {
            if head.starts_with("POST /token") {
                if body.contains("grant_type=authorization_code") {
                    return (
                        200,
                        json!({ "access_token": "browser-src", "expires_in": 3600,
                                "refresh_token": "browser-refresh" })
                        .to_string(),
                    );
                }
                assert!(body.contains("grant_type=refresh_token"), "{body}");
                return granted("browser-src-2", 3600);
            }
            assert!(
                head.starts_with(
                    "POST /v1/projects/-/serviceAccounts/target@p.iam.gserviceaccount.com:generateAccessToken"
                ),
                "{head}"
            );
            let body: Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["scope"], json!([SCOPE, DRIVE_READONLY_SCOPE]));
            let token_val = if head.to_ascii_lowercase().contains("bearer browser-src-2") {
                "imp-2"
            } else {
                "imp-1"
            };
            (
                200,
                json!({ "accessToken": token_val, "expireTime": "2099-01-01T00:00:00Z" })
                    .to_string(),
            )
        })
        .await;
        let (auth, _) = auth(endpoints);
        let mut profile = browser_profile();
        profile.warehouse = Some(WarehouseSettings::BigQuery(sqlly_core::BigQuerySettings {
            include_drive_scope: true,
            ..Default::default()
        }));

        // Browser OAuth with impersonation requests cloud-platform on authorize and impersonates with BigQuery + Drive scopes.
        let target = Some("target@p.iam.gserviceaccount.com");
        let token = auth
            .sign_in(
                &profile,
                target,
                |address| {
                    let address = url::Url::parse(address).unwrap();
                    let values: HashMap<String, String> =
                        address.query_pairs().into_owned().collect();
                    assert_eq!(values["scope"], IMPERSONATION_SOURCE_SCOPE);
                    let host = values["redirect_uri"]
                        .strip_prefix("http://")
                        .unwrap()
                        .to_string();
                    let state = values["state"].clone();
                    tokio::spawn(async move {
                        let mut socket = tokio::net::TcpStream::connect(&host).await.unwrap();
                        let request =
                            format!("GET /?state={state}&code=c0de HTTP/1.1\r\nHost: x\r\n\r\n");
                        socket.write_all(request.as_bytes()).await.unwrap();
                        let mut reply = String::new();
                        let _ = socket.read_to_string(&mut reply).await;
                    });
                    Ok(())
                },
                SignInPages::default(),
            )
            .await
            .unwrap();
        assert_eq!(token.value, "imp-1");

        // Refreshing after rejection refreshes the browser token and re-impersonates.
        let refreshed = auth
            .token(&profile, Some("imp-1"), target)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.value, "imp-2");
    }
}

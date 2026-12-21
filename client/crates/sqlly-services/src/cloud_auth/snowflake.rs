//! Sign-in for Snowflake's SQL API.
//!
//! - Browser OAuth: Snowflake's built-in local-application client, or one a
//!   customer's admin made. Access tokens last about ten minutes and stay in
//!   memory. The refresh token goes to the OS credential store.
//! - Key pair: a short-lived JWT signed with the user's private key.
//!
//! [`sign_in`] is the only function that opens a browser, and only a user's
//! click may call it. [`token_for_profile`] and [`ProfileTokenSource`] are for
//! everything else: when only a browser could help, they return
//! [`SnowflakeAuthError::SignInNeeded`].
//!
//! Pasted tokens (programmatic access tokens and others) are plain secrets on
//! the profile and need nothing from here.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlly_core::warehouse::{WarehouseAuth, WarehouseSettings, is_warehouse_host};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseType, DisplayMessage, SecretRef, StudioError,
    StudioResult,
};
use sqlly_engines::snowflake::TokenSource;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::CloudToken;
use crate::security::authorize_url::{code_challenge_s256, generate_code_verifier, generate_state};

const KEYRING_SERVICE: &str = "SQLLY.snowflake-oauth";

/// Snowflake's built-in OAuth client for desktop programs.
const LOCAL_APPLICATION: &str = "LOCAL_APPLICATION";

/// The server refuses a JWT that lives longer than an hour.
const JWT_LIFETIME: Duration = Duration::from_secs(59 * 60);

/// Refresh a cached key-pair JWT this long before it expires (54 min effective TTL).
const JWT_REFRESH_EARLY: Duration = Duration::from_secs(5 * 60);

/// Used when the token reply does not say; Snowflake's documented default.
const DEFAULT_TOKEN_LIFETIME: u64 = 600;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the browser page may stay open before the sign-in is given up.
const BROWSER_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// A browser may open a connection and never use it.
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(10);

const MAX_CALLBACK_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, thiserror::Error)]
pub enum SnowflakeAuthError {
    #[error("Sign in to Snowflake again for this connection.")]
    SignInNeeded,
    #[error(
        "Snowflake does not accept the built-in desktop sign-in for this account ({0}). Snowflake is still adding it to accounts, and an admin can turn it off. Use a key pair, a programmatic access token or your own OAuth client instead."
    )]
    LocalApplicationUnavailable(String),
    #[error("The private key could not be used: {0}")]
    Key(String),
    #[error(
        "Snowflake refused the key pair. Run DESC USER {user} in Snowflake and compare RSA_PUBLIC_KEY_FP with {fingerprint}. Also check the account ({account}), the user name and this computer's clock."
    )]
    KeyPairRefused {
        account: String,
        user: String,
        fingerprint: String,
    },
    #[error("{0}")]
    InvalidProfile(String),
    #[error("Snowflake sign-in failed: {0}")]
    Refused(String),
    #[error("Snowflake could not be reached for the sign-in: {0}")]
    Unreachable(String),
    #[error("The sign-in was cancelled.")]
    Cancelled,
}

impl SnowflakeAuthError {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::SignInNeeded => {
                DisplayMessage::new("services.snowflake.auth.sign_in_needed", self.to_string())
            }
            Self::LocalApplicationUnavailable(detail) => DisplayMessage::new(
                "services.snowflake.auth.local_application_unavailable",
                self.to_string(),
            )
            .with_arg("detail", detail),
            Self::Key(detail) => {
                DisplayMessage::new("services.snowflake.auth.key_unusable", self.to_string())
                    .with_arg("detail", detail)
            }
            Self::KeyPairRefused {
                account,
                user,
                fingerprint,
            } => DisplayMessage::new("services.snowflake.auth.key_pair_refused", self.to_string())
                .with_arg("account", account)
                .with_arg("user", user)
                .with_arg("fingerprint", fingerprint),
            Self::InvalidProfile(_) | Self::Refused(_) | Self::Unreachable(_) | Self::Cancelled => {
                DisplayMessage::raw(self.to_string())
            }
        }
    }
}

impl From<SnowflakeAuthError> for StudioError {
    fn from(error: SnowflakeAuthError) -> Self {
        match error {
            SnowflakeAuthError::Cancelled => StudioError::QueryCancelled,
            error => StudioError::AuthenticationMessage(error.message()),
        }
    }
}

type AuthResult<T> = Result<T, SnowflakeAuthError>;

/// Where tokens are asked for, and for whom.
#[derive(Debug, Clone)]
struct OAuthClient {
    base_url: String,
    client_id: String,
    client_secret: Option<String>,
    redirect_port: u16,
    role: Option<String>,
    /// Names this sign-in in memory and in the credential store. It holds
    /// the connection's id, so two connections that use the same account as
    /// different people never share a token, and everything the token was
    /// issued for, so an edited connection asks again.
    key: String,
}

impl OAuthClient {
    fn is_built_in(&self) -> bool {
        self.client_id == LOCAL_APPLICATION
    }

    fn scope(&self) -> String {
        oauth_scope(self.role.as_deref())
    }

    fn authorize_url(&self, redirect_uri: &str, state: &str, challenge: &str) -> String {
        let scope = self.scope();
        let query: Vec<String> = [
            ("client_id", self.client_id.as_str()),
            ("response_type", "code"),
            ("redirect_uri", redirect_uri),
            ("state", state),
            ("scope", scope.as_str()),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ]
        .iter()
        .map(|(name, value)| format!("{name}={}", percent_encode(value)))
        .collect();
        format!("{}/oauth/authorize?{}", self.base_url, query.join("&"))
    }
}

/// OAuth `scope` value for a Snowflake sign-in.
///
/// When a role is set on the profile, the token is scoped to that role.
/// When no role is fixed on the profile, `session:role-any` is requested so
/// `USE ROLE` works during the session without breaking the OAuth token.
pub fn oauth_scope(role: Option<&str>) -> String {
    match role.map(str::trim).filter(|r| !r.is_empty()) {
        None => "refresh_token session:role-any".to_string(),
        Some(role) if is_plain(role) => format!("refresh_token session:role:{role}"),
        Some(role) => format!(
            "refresh_token session:role-encoded:{}",
            percent_encode(role)
        ),
    }
}

fn is_plain(role: &str) -> bool {
    role.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$'))
}

fn percent_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(b).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn account_host(profile: &ConnectionProfile) -> AuthResult<String> {
    let typed = profile.server.trim();
    let host = typed
        .strip_prefix("https://")
        .unwrap_or(typed)
        .trim_end_matches('/');
    if is_warehouse_host(DatabaseType::Snowflake, host) {
        return Ok(host.to_ascii_lowercase());
    }
    Err(SnowflakeAuthError::InvalidProfile(format!(
        "\"{typed}\" is not a Snowflake account address."
    )))
}

fn resolve(secret: &SecretRef) -> AuthResult<Option<String>> {
    if secret.is_empty_in_memory() {
        return Ok(None);
    }
    let value = secret
        .resolve()
        .map_err(|e| SnowflakeAuthError::InvalidProfile(e.to_string()))?;
    Ok((!value.is_empty()).then_some(value))
}

fn oauth_client(profile: &ConnectionProfile) -> AuthResult<OAuthClient> {
    let AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth {
        client_id,
        redirect_port,
        client_secret_ref,
        ..
    }) = &profile.authentication
    else {
        return Err(SnowflakeAuthError::InvalidProfile(
            "This connection does not sign in with a browser.".to_string(),
        ));
    };
    let host = account_host(profile)?;
    let client_id = match client_id.trim() {
        "" => LOCAL_APPLICATION,
        id => id,
    };
    let role = match &profile.warehouse {
        Some(WarehouseSettings::Snowflake(settings)) => settings
            .role
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_string),
        _ => None,
    };
    Ok(OAuthClient {
        key: format!(
            "{}|{host}|{client_id}|{}",
            profile.id.0,
            role.as_deref().unwrap_or("")
        ),
        base_url: format!("https://{host}"),
        client_id: client_id.to_string(),
        client_secret: resolve(client_secret_ref)?,
        redirect_port: redirect_port.unwrap_or(0),
        role,
    })
}

/// What is held in memory for one sign-in.
#[derive(Debug, Clone)]
struct Held {
    token: CloudToken,
    /// When a replacement should be fetched, ahead of the expiry.
    stale_at: SystemTime,
    refresh_token: Option<String>,
}

impl Held {
    fn usable(&self) -> bool {
        self.stale_at > SystemTime::now()
    }
}

/// One lock per sign-in: whoever holds it refreshes, and everyone waiting
/// then finds the new token.
type Slot = Arc<tokio::sync::Mutex<Option<Held>>>;

fn slot(key: &str) -> Slot {
    static SLOTS: OnceLock<std::sync::Mutex<HashMap<String, Slot>>> = OnceLock::new();
    SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key.to_string())
        .or_default()
        .clone()
}

/// The credential store can block on a prompt, so it is never called on an
/// async worker.
async fn stored_refresh_token(key: &str) -> Option<String> {
    let key = key.to_string();
    tokio::task::spawn_blocking(move || {
        match keyring::Entry::new(KEYRING_SERVICE, &key).and_then(|e| e.get_password()) {
            Ok(token) => Some(token),
            Err(keyring::Error::NoEntry) => None,
            Err(error) => {
                tracing::warn!(%error, "the Snowflake sign-in could not be read from the credential store");
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

/// A failure costs a new sign-in after a restart and nothing else.
async fn store_refresh_token(key: &str, token: &str) {
    let (key, token) = (key.to_string(), token.to_string());
    let _ = tokio::task::spawn_blocking(move || {
        let written =
            keyring::Entry::new(KEYRING_SERVICE, &key).and_then(|e| e.set_password(&token));
        if let Err(error) = written {
            tracing::warn!(%error, "the Snowflake sign-in could not be kept in the credential store");
        }
    })
    .await;
}

async fn delete_refresh_token(key: &str) {
    let key = key.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = keyring::Entry::new(KEYRING_SERVICE, &key).and_then(|e| e.delete_credential());
    })
    .await;
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct TokenReply {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
    message: Option<String>,
}

fn http() -> AuthResult<reqwest::Client> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // A redirect would hand the code or refresh token to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| SnowflakeAuthError::Unreachable(e.to_string()))
}

/// Read a token reply. `invalid_grant` means the code or refresh token is
/// spent, which only a new sign-in can mend.
fn read_token_reply(client: &OAuthClient, status: u16, body: &[u8]) -> AuthResult<Held> {
    let reply: TokenReply = serde_json::from_slice(body).unwrap_or_default();
    if (200..300).contains(&status)
        && let Some(value) = reply.access_token.filter(|t| !t.is_empty())
    {
        let lifetime = reply.expires_in.unwrap_or(DEFAULT_TOKEN_LIFETIME);
        let now = SystemTime::now();
        return Ok(Held {
            token: CloudToken {
                value,
                expires_at: now + Duration::from_secs(lifetime),
            },
            stale_at: now + Duration::from_secs(lifetime - (lifetime / 4).min(60)),
            refresh_token: reply.refresh_token.filter(|t| !t.is_empty()),
        });
    }
    let error = reply.error.unwrap_or_default();
    let detail = match reply.message.filter(|m| !m.is_empty()) {
        Some(message) => message,
        None if !error.is_empty() => error.clone(),
        None => format!("HTTP {status}"),
    };
    if status >= 500 || status == 429 {
        return Err(SnowflakeAuthError::Unreachable(detail));
    }
    Err(match error.as_str() {
        "invalid_grant" => SnowflakeAuthError::SignInNeeded,
        "invalid_client" if client.is_built_in() => {
            SnowflakeAuthError::LocalApplicationUnavailable(detail)
        }
        _ => SnowflakeAuthError::Refused(detail),
    })
}

async fn request_token(client: &OAuthClient, form: &[(&str, &str)]) -> AuthResult<Held> {
    // The serializer is not `Send`, so it must be gone before the first await.
    let body = {
        let mut body = url::form_urlencoded::Serializer::new(String::new());
        body.extend_pairs(form);
        if client.client_secret.is_none() {
            body.append_pair("client_id", &client.client_id);
        }
        body.finish()
    };
    let mut request = http()?
        .post(format!("{}/oauth/token-request", client.base_url))
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(secret) = &client.client_secret {
        request = request.basic_auth(&client.client_id, Some(secret));
    }
    let reply = request
        .body(body)
        .send()
        .await
        .map_err(|e| SnowflakeAuthError::Unreachable(e.without_url().to_string()))?;
    let status = reply.status().as_u16();
    let body = reply
        .bytes()
        .await
        .map_err(|e| SnowflakeAuthError::Unreachable(e.without_url().to_string()))?;
    read_token_reply(client, status, &body)
}

/// A token from memory or by refreshing. `rejected` is one the server has
/// just refused, so it is replaced even if it should still be valid.
async fn oauth_token(client: &OAuthClient, rejected: Option<&str>) -> AuthResult<CloudToken> {
    let slot = slot(&client.key);
    let mut held = slot.lock().await;
    if let Some(current) = held
        .as_ref()
        .filter(|h| h.usable() && rejected != Some(h.token.value.as_str()))
    {
        return Ok(current.token.clone());
    }
    let refresh_token = match held.as_ref().and_then(|h| h.refresh_token.clone()) {
        Some(token) => token,
        None => stored_refresh_token(&client.key)
            .await
            .ok_or(SnowflakeAuthError::SignInNeeded)?,
    };
    let refreshed = request_token(
        client,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
        ],
    )
    .await;
    let mut fresh = match refreshed {
        Ok(fresh) => fresh,
        Err(error) => {
            if matches!(error, SnowflakeAuthError::SignInNeeded) {
                *held = None;
                delete_refresh_token(&client.key).await;
            }
            return Err(error);
        }
    };
    match &fresh.refresh_token {
        // Stored before the access token is used: a single-use refresh token
        // that is lost here would cost the user another sign-in.
        Some(rotated) if *rotated != refresh_token => {
            store_refresh_token(&client.key, rotated).await;
        }
        Some(_) => {}
        None => fresh.refresh_token = Some(refresh_token),
    }
    let token = fresh.token.clone();
    *held = Some(fresh);
    Ok(token)
}

/// What the key pair claims to be, for comparing with the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyPairIdentity {
    pub account: String,
    pub user: String,
    /// `SHA256:…`, as `DESC USER` shows it in `RSA_PUBLIC_KEY_FP`.
    pub fingerprint: String,
}

impl KeyPairIdentity {
    pub fn subject(&self) -> String {
        format!("{}.{}", self.account, self.user)
    }

    pub fn issuer(&self) -> String {
        format!("{}.{}", self.subject(), self.fingerprint)
    }

    fn refused(&self) -> SnowflakeAuthError {
        SnowflakeAuthError::KeyPairRefused {
            account: self.account.clone(),
            user: self.user.clone(),
            fingerprint: self.fingerprint.clone(),
        }
    }
}

/// The account name a JWT names: without region, cloud or domain.
fn jwt_account(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    let account = [
        ".snowflakecomputing.com",
        ".snowflakecomputing.cn",
        ".snowflakecomputing.us",
    ]
    .iter()
    .find_map(|domain| lower.strip_suffix(domain))
    .unwrap_or(&lower);
    let cut = if account.ends_with(".global") {
        account.split('-').next()
    } else {
        account.split('.').next()
    };
    cut.unwrap_or(account).replace('.', "-").to_uppercase()
}

fn load_key(pem: &str, passphrase: Option<&str>) -> Result<rsa::PrivateKey, String> {
    if pem.contains("BEGIN ENCRYPTED PRIVATE KEY") {
        let passphrase =
            passphrase.ok_or("the key file is encrypted. Enter its passphrase.".to_string())?;
        return rsa::PrivateKey::from_pkcs8_encrypted_pem(pem.trim(), passphrase).map_err(|e| {
            format!("the passphrase is wrong or the encryption is not supported ({e})")
        });
    }
    if pem.contains("BEGIN RSA PRIVATE KEY") {
        return Err(
            "the file is in the older PKCS#1 format. Convert it with: openssl pkcs8 -topk8 -nocrypt -in key.pem -out key.p8"
                .to_string(),
        );
    }
    rsa::PrivateKey::from_pkcs8_pem(pem.trim())
        .map_err(|e| format!("the file does not hold an RSA key in PKCS#8 PEM format ({e})"))
}

fn fingerprint(key: &rsa::PrivateKey) -> Result<String, String> {
    let public = key
        .to_public_key()
        .to_public_key_der()
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "SHA256:{}",
        STANDARD.encode(Sha256::digest(public.as_bytes()))
    ))
}

fn sign_jwt(
    key: &rsa::PrivateKey,
    identity: &KeyPairIdentity,
    now: SystemTime,
) -> Result<CloudToken, String> {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "this computer's clock is set before 1970".to_string())?
        .as_secs();
    let claims = serde_json::json!({
        "iss": identity.issuer(),
        "sub": identity.subject(),
        "iat": seconds,
        "exp": seconds + JWT_LIFETIME.as_secs(),
    });
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = key
        .pkcs1v15_sign::<rsa::sha2::Sha256>(signed.as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(CloudToken {
        value: format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)),
        expires_at: now + JWT_LIFETIME,
    })
}

struct KeyPairLogin {
    account: String,
    user: String,
    key_path: PathBuf,
    passphrase: Option<String>,
}

fn key_pair_login(profile: &ConnectionProfile) -> AuthResult<KeyPairLogin> {
    let AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair {
        username,
        key_path,
        passphrase_ref,
    }) = &profile.authentication
    else {
        return Err(SnowflakeAuthError::InvalidProfile(
            "This connection does not sign in with a key pair.".to_string(),
        ));
    };
    let user = username.trim().to_uppercase();
    if user.is_empty() {
        return Err(SnowflakeAuthError::InvalidProfile(
            "Enter the Snowflake user the key pair belongs to.".to_string(),
        ));
    }
    Ok(KeyPairLogin {
        account: jwt_account(&account_host(profile)?),
        user,
        key_path: key_path.clone(),
        passphrase: resolve(passphrase_ref)?,
    })
}

/// Read the key and sign. Decrypting a key is slow on purpose, so this runs
/// off the async workers.
async fn mint_jwt(login: KeyPairLogin) -> AuthResult<(CloudToken, KeyPairIdentity)> {
    tokio::task::spawn_blocking(move || {
        let pem = std::fs::read_to_string(&login.key_path)
            .map_err(|e| format!("{} could not be read ({e})", login.key_path.display()))?;
        let key = load_key(&pem, login.passphrase.as_deref())?;
        let identity = KeyPairIdentity {
            account: login.account,
            user: login.user,
            fingerprint: fingerprint(&key)?,
        };
        let token = sign_jwt(&key, &identity, SystemTime::now())?;
        Ok((token, identity))
    })
    .await
    .map_err(|e| SnowflakeAuthError::Key(e.to_string()))?
    .map_err(SnowflakeAuthError::Key)
}

/// Cached RS256 key-pair JWT so encrypted PKCS#8 keys are not decrypted on
/// every request.
#[derive(Clone)]
struct CachedJwt {
    token: CloudToken,
    identity: KeyPairIdentity,
    stale_at: SystemTime,
}

impl CachedJwt {
    fn usable(&self, now: SystemTime, rejected: Option<&str>) -> bool {
        self.stale_at > now && rejected != Some(self.token.value.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct JwtCacheKey {
    profile_id: uuid::Uuid,
    key_path: PathBuf,
    account: String,
    user: String,
    passphrase_digest: [u8; 32],
}

impl JwtCacheKey {
    fn new(profile_id: uuid::Uuid, login: &KeyPairLogin) -> Self {
        let mut hasher = Sha256::new();
        if let Some(passphrase) = &login.passphrase {
            hasher.update(b"pw:");
            hasher.update(passphrase.as_bytes());
        } else {
            hasher.update(b"plain");
        }
        Self {
            profile_id,
            key_path: login.key_path.clone(),
            account: login.account.clone(),
            user: login.user.clone(),
            passphrase_digest: hasher.finalize().into(),
        }
    }
}

type JwtSlot = Arc<tokio::sync::Mutex<Option<CachedJwt>>>;

fn jwt_slot(key: &JwtCacheKey) -> JwtSlot {
    static JWT_SLOTS: OnceLock<std::sync::Mutex<HashMap<JwtCacheKey, JwtSlot>>> = OnceLock::new();
    JWT_SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key.clone())
        .or_default()
        .clone()
}

/// Return a cached key-pair JWT when still fresh (within the 59-min TTL minus
/// 5-min early refresh) and not `rejected`, otherwise mint and cache a new one.
async fn cached_jwt(
    profile_id: uuid::Uuid,
    login: KeyPairLogin,
    rejected: Option<&str>,
) -> AuthResult<(CloudToken, KeyPairIdentity)> {
    let key = JwtCacheKey::new(profile_id, &login);
    let slot = jwt_slot(&key);
    let mut held = slot.lock().await;
    if let Some(current) = held
        .as_ref()
        .filter(|entry| entry.usable(SystemTime::now(), rejected))
    {
        return Ok((current.token.clone(), current.identity.clone()));
    }
    let (token, identity) = mint_jwt(login).await?;
    let stale_at = token
        .expires_at
        .checked_sub(JWT_REFRESH_EARLY)
        .unwrap_or(UNIX_EPOCH);
    *held = Some(CachedJwt {
        token: token.clone(),
        identity: identity.clone(),
        stale_at,
    });
    Ok((token, identity))
}

/// The account, user and fingerprint the key pair signs in with.
pub async fn key_pair_identity(profile: &ConnectionProfile) -> AuthResult<KeyPairIdentity> {
    Ok(cached_jwt(profile.id.0, key_pair_login(profile)?, None)
        .await?
        .1)
}

/// A token for the profile without asking anyone anything: from memory, with
/// the stored refresh token, or signed with the key. `Ok(None)` when the
/// profile brings its own token. Never opens a browser.
pub async fn token_for_profile(profile: &ConnectionProfile) -> AuthResult<Option<CloudToken>> {
    match &profile.authentication {
        AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth { .. }) => {
            oauth_token(&oauth_client(profile)?, None).await.map(Some)
        }
        AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair { .. }) => {
            let (token, _) = cached_jwt(profile.id.0, key_pair_login(profile)?, None).await?;
            Ok(Some(token))
        }
        _ => Ok(None),
    }
}

/// Forget the sign-in, in memory and in the credential store.
pub async fn sign_out(profile: &ConnectionProfile) -> AuthResult<()> {
    let client = oauth_client(profile)?;
    *slot(&client.key).lock().await = None;
    delete_refresh_token(&client.key).await;
    Ok(())
}

/// Sign in with the browser. Call this only for a user's own action:
/// `open_browser` receives the address to show.
pub async fn sign_in(
    profile: &ConnectionProfile,
    open_browser: impl FnOnce(&str) -> Result<(), String> + Send,
    cancel: &CancellationToken,
) -> AuthResult<CloudToken> {
    sign_in_with(&oauth_client(profile)?, open_browser, cancel).await
}

async fn sign_in_with(
    client: &OAuthClient,
    open_browser: impl FnOnce(&str) -> Result<(), String> + Send,
    cancel: &CancellationToken,
) -> AuthResult<CloudToken> {
    let listener = TcpListener::bind(("127.0.0.1", client.redirect_port))
        .await
        .map_err(|e| {
            SnowflakeAuthError::Refused(format!(
                "port {} on this computer is not available ({e})",
                client.redirect_port
            ))
        })?;
    let port = listener
        .local_addr()
        .map_err(|e| SnowflakeAuthError::Refused(e.to_string()))?
        .port();
    let redirect_uri = format!("http://127.0.0.1:{port}/");
    let state = generate_state();
    let verifier = generate_code_verifier();
    let url = client.authorize_url(&redirect_uri, &state, &code_challenge_s256(&verifier));
    open_browser(&url).map_err(|e| {
        SnowflakeAuthError::Refused(format!("the browser could not be opened ({e})"))
    })?;
    let code = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SnowflakeAuthError::Cancelled),
        code = tokio::time::timeout(BROWSER_DEADLINE, wait_for_code(listener, &state)) => {
            code.map_err(|_| {
                SnowflakeAuthError::Refused("the browser sign-in took too long".to_string())
            })??
        }
    };
    let grant = [
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("code_verifier", verifier.as_str()),
    ];
    let exchange = request_token(client, &grant);
    let held = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SnowflakeAuthError::Cancelled),
        held = exchange => held.map_err(|error| match error {
            // The sign-in has only just happened, so "sign in" is no answer.
            SnowflakeAuthError::SignInNeeded => SnowflakeAuthError::Refused(
                "Snowflake did not accept the code the browser returned".to_string(),
            ),
            other => other,
        })?,
    };
    let slot = slot(&client.key);
    let mut current = slot.lock().await;
    match &held.refresh_token {
        Some(token) => store_refresh_token(&client.key, token).await,
        // An admin can turn refresh tokens off. One kept from an earlier
        // sign-in may belong to someone else.
        None => delete_refresh_token(&client.key).await,
    }
    let token = held.token.clone();
    *current = Some(held);
    Ok(token)
}

/// What one request to the callback address means.
#[derive(Debug, PartialEq, Eq)]
enum Callback {
    Code(String),
    Denied(String),
    /// Not the answer to this sign-in: an icon request, or a forged one.
    Unrelated,
}

fn read_callback(head: &str, state: &str) -> Callback {
    let mut words = head.lines().next().unwrap_or("").split(' ');
    let (Some("GET"), Some(target)) = (words.next(), words.next()) else {
        return Callback::Unrelated;
    };
    let Some((path, query)) = target.split_once('?') else {
        return Callback::Unrelated;
    };
    if !path.starts_with('/') {
        return Callback::Unrelated;
    }
    let values: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    if values.get("state").map(String::as_str) != Some(state) {
        return Callback::Unrelated;
    }
    if let Some(code) = values.get("code").filter(|c| !c.is_empty()) {
        return Callback::Code(code.clone());
    }
    let reason = values
        .get("error_description")
        .or_else(|| values.get("error"))
        .cloned()
        .unwrap_or_else(|| "the browser returned no code".to_string());
    Callback::Denied(reason)
}

async fn wait_for_code(listener: TcpListener, state: &str) -> AuthResult<String> {
    let (answers, mut answer) = tokio::sync::mpsc::channel(1);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let Ok((socket, _)) = accepted else { continue };
                let (answers, state) = (answers.clone(), state.to_string());
                tokio::spawn(async move {
                    let callback = serve_callback(socket, &state).await;
                    if callback != Callback::Unrelated {
                        let _ = answers.send(callback).await;
                    }
                });
            }
            Some(callback) = answer.recv() => match callback {
                Callback::Code(code) => return Ok(code),
                Callback::Denied(reason) => return Err(SnowflakeAuthError::Refused(reason)),
                Callback::Unrelated => {}
            }
        }
    }
}

async fn serve_callback(mut socket: TcpStream, state: &str) -> Callback {
    let mut head = Vec::new();
    let read = async {
        let mut chunk = [0u8; 2048];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_CALLBACK_BYTES {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
    };
    if tokio::time::timeout(CALLBACK_READ_TIMEOUT, read)
        .await
        .is_err()
    {
        return Callback::Unrelated;
    }
    let callback = read_callback(&String::from_utf8_lossy(&head), state);
    let (status, text) = match &callback {
        Callback::Code(_) => ("200 OK", "You are signed in. Return to SQLLY."),
        Callback::Denied(_) => (
            "200 OK",
            "The sign-in did not succeed. Return to SQLLY for details.",
        ),
        Callback::Unrelated => ("404 Not Found", "Not found"),
    };
    let page = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = socket.write_all(page.as_bytes()).await;
    let _ = socket.shutdown().await;
    callback
}

/// Replaces a token the server refuses in the middle of a run. Hand it to
/// `sqlly_engines::snowflake::open_client_with`.
pub struct ProfileTokenSource {
    profile: ConnectionProfile,
}

impl ProfileTokenSource {
    pub fn new(profile: &ConnectionProfile) -> Self {
        Self {
            profile: profile.clone(),
        }
    }
}

/// When a JWT this module signed expires.
fn jwt_expiry(token: &str) -> Option<SystemTime> {
    let claims = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&claims).ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(claims.get("exp")?.as_u64()?))
}

#[async_trait]
impl TokenSource for ProfileTokenSource {
    async fn refresh(&self, rejected: &str) -> StudioResult<String> {
        match &self.profile.authentication {
            AuthenticationType::Warehouse(WarehouseAuth::BrowserOAuth { .. }) => {
                let client = oauth_client(&self.profile)?;
                Ok(oauth_token(&client, Some(rejected)).await?.value)
            }
            AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair { .. }) => {
                let (token, identity) = cached_jwt(
                    self.profile.id.0,
                    key_pair_login(&self.profile)?,
                    Some(rejected),
                )
                .await?;
                // A refused token that had not expired would be refused again:
                // the key, user or account is wrong.
                if jwt_expiry(rejected).is_some_and(|at| at > SystemTime::now()) {
                    return Err(identity.refused().into());
                }
                Ok(token.value)
            }
            _ => Err(SnowflakeAuthError::SignInNeeded.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::pkcs8::{EncodePrivateKey, LineEnding, PrivateKeyInfoRef};
    use std::sync::Mutex;

    /// A token endpoint that answers from a script and records the forms.
    async fn token_server(replies: Vec<(u16, &'static str)>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap();
                    request.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&request).to_string();
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|l| {
                                let (name, value) = l.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if body.len() >= length {
                            log.lock().unwrap().push(text);
                            break;
                        }
                    }
                    assert!(n > 0, "the request ended early");
                }
                let reply = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
                let _ = socket.shutdown().await;
            }
        });
        (base, seen)
    }

    fn client(base_url: &str, name: &str) -> OAuthClient {
        OAuthClient {
            base_url: base_url.to_string(),
            client_id: LOCAL_APPLICATION.to_string(),
            client_secret: None,
            redirect_port: 0,
            role: None,
            key: format!("test|{name}"),
        }
    }

    fn stored(client: &OAuthClient) -> Option<String> {
        keyring::Entry::new(KEYRING_SERVICE, &client.key)
            .unwrap()
            .get_password()
            .ok()
    }

    fn store(client: &OAuthClient, token: &str) {
        keyring::Entry::new(KEYRING_SERVICE, &client.key)
            .unwrap()
            .set_password(token)
            .unwrap();
    }

    const FIRST: &str =
        r#"{"access_token":"a1","refresh_token":"r1","token_type":"Bearer","expires_in":600}"#;
    const ROTATED: &str =
        r#"{"access_token":"a2","refresh_token":"r2","token_type":"Bearer","expires_in":600}"#;
    const NOT_ROTATED: &str = r#"{"access_token":"a3","token_type":"Bearer","expires_in":600}"#;
    const SPENT: &str = r#"{"data":null,"message":"Invalid refresh token.","code":null,"success":false,"error":"invalid_grant"}"#;
    const UNKNOWN_CLIENT: &str = r#"{"data":null,"message":"This is an invalid client.","code":null,"success":false,"error":"invalid_client"}"#;

    #[test]
    fn the_authorize_address_carries_pkce_state_and_role() {
        let mut c = client("https://a.snowflakecomputing.com", "url");
        let url = c.authorize_url("http://127.0.0.1:5000/", "st", "ch");
        assert!(url.starts_with(
            "https://a.snowflakecomputing.com/oauth/authorize?client_id=LOCAL_APPLICATION&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A5000%2F&state=st&scope=refresh_token%20session%3Arole-any&"
        ));
        assert!(url.ends_with("code_challenge=ch&code_challenge_method=S256"));
        assert_eq!(oauth_scope(None), "refresh_token session:role-any");
        assert_eq!(oauth_scope(Some("  ")), "refresh_token session:role-any");
        c.role = Some("ANALYST".into());
        assert_eq!(c.scope(), "refresh_token session:role:ANALYST");
        c.role = Some("AUTH SNOWFLAKE".into());
        assert_eq!(
            c.scope(),
            "refresh_token session:role-encoded:AUTH%20SNOWFLAKE"
        );
    }

    #[test]
    fn only_the_answer_to_this_sign_in_is_accepted() {
        let read = |line: &str| read_callback(&format!("{line} HTTP/1.1\r\n\r\n"), "s");
        assert_eq!(
            read("GET /?code=a%2Fb&state=s"),
            Callback::Code("a/b".into())
        );
        assert_eq!(
            read("GET /snowflake/oauth-redirect?code=a%2Fb&state=s"),
            Callback::Code("a/b".into())
        );
        assert_eq!(
            read("GET /callback/oauth?error=access_denied&state=s"),
            Callback::Denied("access_denied".into())
        );
        assert_eq!(
            read("GET /?error=access_denied&state=s"),
            Callback::Denied("access_denied".into())
        );
        for line in [
            "GET /favicon.ico",
            "GET /snowflake/oauth-redirect?code=a&state=other",
            "GET /?code=a&state=other",
            "GET /?code=a",
            "GET http://evil/?code=a&state=s",
            "POST /?code=a&state=s",
            "",
        ] {
            assert_eq!(read(line), Callback::Unrelated, "{line}");
        }
    }

    async fn get(url: &str) {
        let url = url::Url::parse(url).unwrap();
        let mut socket = TcpStream::connect(("127.0.0.1", url.port().unwrap()))
            .await
            .unwrap();
        let target = format!("{}?{}", url.path(), url.query().unwrap_or(""));
        socket
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut reply = Vec::new();
        let _ = socket.read_to_end(&mut reply).await;
    }

    #[tokio::test]
    async fn a_browser_sign_in_is_kept_and_reused() {
        keyring::mock::install();
        let (base, seen) = token_server(vec![(200, FIRST)]).await;
        let client = client(&base, "browser");
        let token = sign_in_with(
            &client,
            |url| {
                let url = url::Url::parse(url).unwrap();
                let value = |name: &str| {
                    url.query_pairs()
                        .find(|(k, _)| k == name)
                        .unwrap()
                        .1
                        .to_string()
                };
                let (redirect, state) = (value("redirect_uri"), value("state"));
                tokio::spawn(async move {
                    get(&format!("{redirect}?code=forged&state=wrong")).await;
                    get(&format!("{redirect}?code=c1&state={state}")).await;
                });
                Ok(())
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(token.value, "a1");
        assert_eq!(stored(&client).as_deref(), Some("r1"));
        // Answered from memory: the server has no second reply.
        assert_eq!(oauth_token(&client, None).await.unwrap().value, "a1");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        for part in [
            "grant_type=authorization_code",
            "code=c1",
            "code_verifier=",
            "client_id=LOCAL_APPLICATION",
        ] {
            assert!(seen[0].contains(part), "{part}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_sign_in_ends_at_once() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = sign_in_with(
            &client("http://127.0.0.1:9", "cancelled"),
            |_| Ok(()),
            &cancel,
        )
        .await;
        assert!(matches!(result, Err(SnowflakeAuthError::Cancelled)));
    }

    #[tokio::test]
    async fn a_rotated_refresh_token_is_stored_and_an_unrotated_one_kept() {
        keyring::mock::install();
        let (base, seen) = token_server(vec![(200, ROTATED), (200, NOT_ROTATED)]).await;
        let client = client(&base, "rotated");
        store(&client, "r1");
        assert_eq!(oauth_token(&client, None).await.unwrap().value, "a2");
        assert_eq!(stored(&client).as_deref(), Some("r2"));
        assert_eq!(oauth_token(&client, Some("a2")).await.unwrap().value, "a3");
        assert_eq!(stored(&client).as_deref(), Some("r2"));
        let seen = seen.lock().unwrap();
        assert!(seen[0].contains("refresh_token=r1"));
        assert!(seen[1].contains("refresh_token=r2"));
    }

    #[tokio::test]
    async fn callers_that_hit_the_same_refusal_share_one_refresh() {
        keyring::mock::install();
        // A second request would wait for a reply that never comes.
        let (base, seen) = token_server(vec![(200, ROTATED)]).await;
        let client = client(&base, "shared");
        store(&client, "r1");
        let (a, b, c) = tokio::join!(
            oauth_token(&client, Some("old")),
            oauth_token(&client, Some("old")),
            oauth_token(&client, None),
        );
        for token in [a, b, c] {
            assert_eq!(token.unwrap().value, "a2");
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_spent_refresh_token_asks_for_a_sign_in_and_is_forgotten() {
        keyring::mock::install();
        let (base, _) = token_server(vec![(400, SPENT)]).await;
        let client = client(&base, "spent");
        store(&client, "r1");
        assert!(matches!(
            oauth_token(&client, None).await,
            Err(SnowflakeAuthError::SignInNeeded)
        ));
        assert_eq!(stored(&client), None);
        // Nothing is stored now, so this does not reach the server.
        assert!(matches!(
            oauth_token(&client, None).await,
            Err(SnowflakeAuthError::SignInNeeded)
        ));
    }

    #[tokio::test]
    async fn an_outage_does_not_cost_the_sign_in() {
        keyring::mock::install();
        let (base, _) = token_server(vec![(503, "<html>"), (200, "{\"access_to")]).await;
        let client = client(&base, "outage");
        store(&client, "r1");
        assert!(matches!(
            oauth_token(&client, None).await,
            Err(SnowflakeAuthError::Unreachable(_))
        ));
        assert!(matches!(
            oauth_token(&client, None).await,
            Err(SnowflakeAuthError::Refused(_))
        ));
        assert_eq!(stored(&client).as_deref(), Some("r1"));
    }

    #[test]
    fn a_missing_built_in_client_is_explained() {
        let built_in = client("", "x");
        let error = read_token_reply(&built_in, 400, UNKNOWN_CLIENT.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("key pair"), "{error}");
        let own = OAuthClient {
            client_id: "abc".into(),
            ..built_in
        };
        assert!(matches!(
            read_token_reply(&own, 400, UNKNOWN_CLIENT.as_bytes()),
            Err(SnowflakeAuthError::Refused(text)) if text == "This is an invalid client."
        ));
    }

    #[test]
    fn the_account_in_a_jwt_has_no_region() {
        for (host, account) in [
            ("myorg-acct.snowflakecomputing.com", "MYORG-ACCT"),
            ("xy12345.us-east-1.aws.snowflakecomputing.com", "XY12345"),
            ("acct-x1y2.global.snowflakecomputing.com", "ACCT"),
            ("myorg-gov.snowflakecomputing.us", "MYORG-GOV"),
            ("ab12345.us-gov-west-1.aws.snowflakecomputing.us", "AB12345"),
            (
                "cn12345.cn-northwest-1.aws.snowflakecomputing.cn",
                "CN12345",
            ),
            ("MYORG-GOV.SnowflakeComputing.US", "MYORG-GOV"),
        ] {
            assert_eq!(jwt_account(host), account, "{host}");
        }
    }

    // 1024 bits keeps key generation quick in debug builds.
    fn test_key() -> rsa::PrivateKey {
        rsa::PrivateKey::new(&mut rand::rng(), 1024).unwrap()
    }

    #[test]
    fn a_jwt_names_the_key_and_verifies() {
        let key = test_key();
        let identity = KeyPairIdentity {
            account: "MYORG-ACCT".into(),
            user: "JANE".into(),
            fingerprint: fingerprint(&key).unwrap(),
        };
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let token = sign_jwt(&key, &identity, now).unwrap().value;
        let (signed, signature) = token.rsplit_once('.').unwrap();
        key.to_public_key()
            .pkcs1v15_verify::<rsa::sha2::Sha256>(
                signed.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .unwrap();
        let claims = signed.split_once('.').unwrap().1;
        let claims: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
        assert_eq!(claims["sub"], "MYORG-ACCT.JANE");
        assert_eq!(
            claims["iss"],
            format!("MYORG-ACCT.JANE.{}", identity.fingerprint)
        );
        assert_eq!(claims["exp"], 1_700_003_540);
        assert_eq!(
            jwt_expiry(&token),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_003_540))
        );
    }

    #[test]
    fn plain_and_encrypted_keys_load() {
        let key = test_key();
        let expected = fingerprint(&key).unwrap();
        let plain = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let der = key.to_pkcs8_der().unwrap();
        let sealed = PrivateKeyInfoRef::try_from(der.as_bytes())
            .unwrap()
            .encrypt_with_rng(&mut rand::rng(), "pw")
            .unwrap()
            .to_pem("ENCRYPTED PRIVATE KEY", LineEnding::CRLF)
            .unwrap();
        for (pem, passphrase) in [(&plain, None), (&sealed, Some("pw"))] {
            let loaded = load_key(pem, passphrase).unwrap();
            assert_eq!(fingerprint(&loaded).unwrap(), expected);
        }
        assert!(load_key(&sealed, None).unwrap_err().contains("passphrase"));
        assert!(
            load_key(&sealed, Some("no"))
                .unwrap_err()
                .contains("passphrase is wrong")
        );
        assert!(
            load_key("-----BEGIN RSA PRIVATE KEY-----", None)
                .unwrap_err()
                .contains("PKCS#1")
        );
        assert!(load_key("garbage", None).is_err());
    }

    #[tokio::test]
    async fn a_refused_key_pair_is_explained_and_an_expired_one_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.p8");
        let key = test_key();
        std::fs::write(&path, key.to_pkcs8_pem(LineEnding::LF).unwrap().as_bytes()).unwrap();
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "myorg-acct.snowflakecomputing.com",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Snowflake;
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair {
            username: "jane".into(),
            key_path: path,
            passphrase_ref: SecretRef::empty_in_memory(),
        });
        let identity = key_pair_identity(&profile).await.unwrap();
        let source = ProfileTokenSource::new(&profile);
        let current = token_for_profile(&profile).await.unwrap().unwrap().value;
        let error = source.refresh(&current).await.unwrap_err().to_string();
        assert!(error.contains(&identity.fingerprint), "{error}");
        assert!(error.contains("DESC USER JANE"), "{error}");

        let old = sign_jwt(
            &key,
            &identity,
            SystemTime::now() - Duration::from_secs(7200),
        )
        .unwrap()
        .value;
        assert!(source.refresh(&old).await.is_ok());
    }

    #[tokio::test]
    async fn key_pair_jwt_is_cached_and_refreshed_early_or_on_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cached_key.p8");
        let key = test_key();
        let pem = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        std::fs::write(&path, pem.as_bytes()).unwrap();

        let mut profile = ConnectionProfile::sql_login(
            "t",
            "myorg-acct.snowflakecomputing.com",
            "",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Snowflake;
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::SnowflakeKeyPair {
            username: "cached_user".into(),
            key_path: path.clone(),
            passphrase_ref: SecretRef::empty_in_memory(),
        });

        let first = token_for_profile(&profile).await.unwrap().unwrap();
        // Removing the key file proves the second call hits the in-memory cache
        // instead of reading/decrypting from disk again.
        std::fs::remove_file(&path).unwrap();
        let second = token_for_profile(&profile).await.unwrap().unwrap();
        assert_eq!(first.value, second.value);

        // Passing the cached token as `rejected` bypasses the cache and tries
        // to re-mint from disk (failing now because the file is gone).
        let login = key_pair_login(&profile).unwrap();
        assert!(
            cached_jwt(profile.id.0, login, Some(&first.value))
                .await
                .is_err()
        );

        // Restoring the key and marking the cached entry stale triggers a fresh
        // mint (simulating the 5-minute early refresh window).
        std::fs::write(&path, pem.as_bytes()).unwrap();
        let login = key_pair_login(&profile).unwrap();
        let key_id = JwtCacheKey::new(profile.id.0, &login);
        {
            let slot = jwt_slot(&key_id);
            let mut guard = slot.lock().await;
            let entry = guard.as_mut().unwrap();
            entry.stale_at = SystemTime::now() - Duration::from_secs(1);
        }
        let refreshed = token_for_profile(&profile).await.unwrap().unwrap();
        assert!(refreshed.expires_at > SystemTime::now() + JWT_REFRESH_EARLY);
    }
}

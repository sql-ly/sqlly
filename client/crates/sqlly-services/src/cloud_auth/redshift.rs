//! AWS IAM sign-in for Amazon Redshift.
//!
//! The wire protocol only takes a user name and a password, so AWS hands out
//! a temporary pair for an IAM identity:
//!
//! - a provisioned cluster answers `GetClusterCredentialsWithIAM`, which maps
//!   the IAM identity to a database user, or `GetClusterCredentials` when the
//!   profile names a database user;
//! - a Serverless workgroup answers `GetCredentials`, which always maps the
//!   IAM identity.
//!
//! The pair lasts up to an hour and only matters while a session opens; a
//! session that is already open outlives it. It is kept in memory and in the
//! OS credential store, and replaced shortly before it expires. Concurrent
//! connects share one request. Nothing here opens a browser: AWS credentials
//! come from the standard chain, and a missing SSO session is an error that
//! says how to sign in.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use aws_credential_types::Credentials;
use sha2::{Digest, Sha256};
use sqlly_core::warehouse::{RedshiftDeployment, WarehouseAuth, WarehouseSettings};
use sqlly_core::{AuthenticationType, ConnectionProfile, DisplayMessage, StudioError};

use super::CloudAuthError;
use super::aws::{self, ApiRequest};

const KEYRING_SERVICE: &str = "SQLLY.redshift-iam";
/// Replace the pair this long before it expires, so one that is handed out
/// still works when the connection gets to use it.
const REFRESH_EARLY: Duration = Duration::from_secs(300);
/// The longest lifetime both APIs grant.
const LIFETIME_SECONDS: u32 = 3600;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Both answers are a few hundred bytes.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const DEFAULT_DATABASE: &str = "dev";

#[derive(Debug, thiserror::Error)]
pub enum RedshiftAuthError {
    #[error(
        "SQLly cannot tell which cluster or workgroup {0} belongs to. Choose the deployment and its name in the connection settings."
    )]
    UnknownTarget(String),
    #[error("The AWS region is missing or not valid. Enter it in the connection settings.")]
    Region,
    #[error(
        "Amazon Redshift Serverless always signs in as the IAM identity. Clear the database user to connect."
    )]
    ServerlessUser,
    #[error("AWS refused to issue a temporary Amazon Redshift password: {0}")]
    Refused(String),
    #[error("AWS could not be reached for a temporary Amazon Redshift password: {0}")]
    Unreachable(String),
    #[error("AWS sent an answer SQLly could not read: {0}")]
    Malformed(&'static str),
    #[error(transparent)]
    Aws(#[from] CloudAuthError),
}

impl RedshiftAuthError {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::UnknownTarget(host) => {
                DisplayMessage::new("services.redshift.iam.unknown_target", self.to_string())
                    .with_arg("host", host)
            }
            Self::Region => DisplayMessage::new("services.redshift.iam.region", self.to_string()),
            Self::ServerlessUser => {
                DisplayMessage::new("services.redshift.iam.serverless_user", self.to_string())
            }
            Self::Refused(detail) => {
                DisplayMessage::new("services.redshift.iam.refused", self.to_string())
                    .with_arg("detail", detail.as_str())
            }
            Self::Unreachable(detail) => {
                DisplayMessage::new("services.redshift.iam.unreachable", self.to_string())
                    .with_arg("detail", detail.as_str())
            }
            Self::Malformed(detail) => {
                DisplayMessage::new("services.redshift.iam.malformed", self.to_string())
                    .with_arg("detail", *detail)
            }
            Self::Aws(error) => error.message(),
        }
    }
}

impl From<RedshiftAuthError> for StudioError {
    fn from(error: RedshiftAuthError) -> Self {
        StudioError::AuthenticationMessage(error.message())
    }
}

/// A temporary database login.
#[derive(Clone, PartialEq, Eq)]
pub struct RedshiftCredentials {
    /// As AWS returned it (`IAM:ann`, `IAMR:role`). It is the login name and
    /// must be sent unchanged.
    pub user: String,
    pub password: String,
    pub expires_at: SystemTime,
}

impl std::fmt::Debug for RedshiftCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedshiftCredentials")
            .field("user", &self.user)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

impl RedshiftCredentials {
    fn is_fresh(&self, now: SystemTime) -> bool {
        self.expires_at > now + REFRESH_EARLY
    }

    fn encode(&self) -> String {
        let expires = self
            .expires_at
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        serde_json::json!({"user": self.user, "password": self.password, "expires": expires})
            .to_string()
    }

    fn decode(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let field = |name: &str| Some(value.get(name)?.as_str()?.to_string());
        Some(Self {
            user: field("user")?,
            password: field("password")?,
            expires_at: SystemTime::UNIX_EPOCH
                .checked_add(Duration::from_secs(value.get("expires")?.as_u64()?))?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Provisioned { cluster_id: String },
    Serverless { workgroup: String },
}

/// The deployment an IAM request is about, and the region that answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub target: Target,
    pub region: String,
}

/// Work out the deployment from the profile's settings, or from the endpoint
/// host AWS gave it: `<cluster>.<id>.<region>.redshift.amazonaws.com` or
/// `<workgroup>.<account>.<region>.redshift-serverless.amazonaws.com`.
pub fn resolve_endpoint(profile: &ConnectionProfile) -> Result<Endpoint, RedshiftAuthError> {
    let settings = match &profile.warehouse {
        Some(WarehouseSettings::Redshift(settings)) => settings.clone(),
        _ => Default::default(),
    };
    let host = profile
        .server
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let detected = endpoint_from_host(&host);
    let target = match settings.deployment {
        RedshiftDeployment::Provisioned { cluster_id } if !cluster_id.trim().is_empty() => {
            Target::Provisioned {
                cluster_id: cluster_id.trim().to_string(),
            }
        }
        RedshiftDeployment::Serverless { workgroup } if !workgroup.trim().is_empty() => {
            Target::Serverless {
                workgroup: workgroup.trim().to_string(),
            }
        }
        _ => detected
            .as_ref()
            .and_then(|(target, _)| target.clone())
            .ok_or_else(|| RedshiftAuthError::UnknownTarget(host.clone()))?,
    };
    let region = settings
        .region
        .map(|region| region.trim().to_string())
        .filter(|region| !region.is_empty())
        .or_else(|| detected.map(|(_, region)| region))
        .filter(|region| is_region(region))
        .ok_or(RedshiftAuthError::Region)?;
    Ok(Endpoint { target, region })
}

/// The region, and the deployment when the host names it. A managed VPC
/// endpoint (`<name>-endpoint-<id>…`) carries its own name, not the
/// cluster's.
fn endpoint_from_host(host: &str) -> Option<(Option<Target>, String)> {
    let host = host.strip_suffix(".cn").unwrap_or(host);
    let (labels, serverless) = match host.strip_suffix(".redshift-serverless.amazonaws.com") {
        Some(labels) => (labels, true),
        None => (host.strip_suffix(".redshift.amazonaws.com")?, false),
    };
    let labels: Vec<&str> = labels.split('.').collect();
    let [name, _, region] = labels.as_slice() else {
        return None;
    };
    let target = if name.contains("-endpoint-") {
        None
    } else if serverless {
        Some(Target::Serverless {
            workgroup: name.to_string(),
        })
    } else {
        Some(Target::Provisioned {
            cluster_id: name.to_string(),
        })
    };
    Some((target, region.to_string()))
}

/// The region becomes part of the host the signed request goes to, so only
/// the characters of a region name may pass.
fn is_region(region: &str) -> bool {
    (5..=32).contains(&region.len())
        && region.contains('-')
        && !region.starts_with('-')
        && !region.ends_with('-')
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// One request for a temporary login, ready to sign.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CredentialRequest {
    url: String,
    service: &'static str,
    region: String,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
}

fn credential_request(
    endpoint: &Endpoint,
    database: &str,
    db_user: &str,
) -> Result<CredentialRequest, RedshiftAuthError> {
    let region = &endpoint.region;
    let domain = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    let request = |service: &'static str, headers, body| CredentialRequest {
        url: format!("https://{service}.{region}.{domain}/"),
        service,
        region: region.clone(),
        headers,
        body,
    };
    match &endpoint.target {
        Target::Provisioned { cluster_id } => {
            let duration = LIFETIME_SECONDS.to_string();
            let mut fields = vec![
                ("Version", "2012-12-01"),
                ("ClusterIdentifier", cluster_id.as_str()),
                ("DbName", database),
                ("DurationSeconds", duration.as_str()),
            ];
            if db_user.is_empty() {
                fields.push(("Action", "GetClusterCredentialsWithIAM"));
            } else {
                fields.push(("Action", "GetClusterCredentials"));
                fields.push(("DbUser", db_user));
                // Signing in must never create a user.
                fields.push(("AutoCreate", "false"));
            }
            let body = fields
                .iter()
                .map(|(name, value)| format!("{name}={}", form_value(value)))
                .collect::<Vec<_>>()
                .join("&");
            Ok(request(
                "redshift",
                vec![(
                    "content-type",
                    "application/x-www-form-urlencoded; charset=utf-8",
                )],
                body,
            ))
        }
        Target::Serverless { workgroup } => {
            if !db_user.is_empty() {
                return Err(RedshiftAuthError::ServerlessUser);
            }
            Ok(request(
                "redshift-serverless",
                vec![
                    ("content-type", "application/x-amz-json-1.1"),
                    ("x-amz-target", "RedshiftServerless.GetCredentials"),
                ],
                serde_json::json!({
                    "workgroupName": workgroup,
                    "dbName": database,
                    "durationSeconds": LIFETIME_SECONDS,
                })
                .to_string(),
            ))
        }
    }
}

fn form_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Read an answer. Error texts never quote the body of a successful answer,
/// because it holds the password.
fn decode_response(
    target: &Target,
    status: u16,
    body: &str,
) -> Result<RedshiftCredentials, RedshiftAuthError> {
    if !(200..300).contains(&status) {
        return Err(RedshiftAuthError::Refused(refusal(status, body)));
    }
    let (user, password, expires_at) = match target {
        Target::Provisioned { .. } => {
            let document = roxmltree::Document::parse(body)
                .map_err(|_| RedshiftAuthError::Malformed("it is not complete XML"))?;
            let field = |name| xml_text(&document, name);
            (
                field("DbUser"),
                field("DbPassword"),
                field("Expiration").and_then(|text| parse_timestamp(&text)),
            )
        }
        Target::Serverless { .. } => {
            let value: serde_json::Value = serde_json::from_str(body)
                .map_err(|_| RedshiftAuthError::Malformed("it is not complete JSON"))?;
            let field = |name: &str| Some(value.get(name)?.as_str()?.to_string());
            // The service model says epoch seconds, possibly with a fraction.
            let expires = value.get("expiration").and_then(|expires| {
                expires
                    .as_f64()
                    .and_then(epoch_seconds)
                    .or_else(|| parse_timestamp(expires.as_str()?))
            });
            (field("dbUser"), field("dbPassword"), expires)
        }
    };
    let present = |text: Option<String>| text.filter(|text| !text.is_empty());
    Ok(RedshiftCredentials {
        user: present(user).ok_or(RedshiftAuthError::Malformed("the user name is missing"))?,
        password: present(password)
            .ok_or(RedshiftAuthError::Malformed("the password is missing"))?,
        expires_at: expires_at.ok_or(RedshiftAuthError::Malformed("the expiry is missing"))?,
    })
}

fn xml_text(document: &roxmltree::Document<'_>, name: &str) -> Option<String> {
    document
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == name)?
        .text()
        .map(|text| text.trim().to_string())
}

fn epoch_seconds(seconds: f64) -> Option<SystemTime> {
    let seconds = Duration::try_from_secs_f64(seconds).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(seconds)
}

fn parse_timestamp(text: &str) -> Option<SystemTime> {
    let seconds = chrono::DateTime::parse_from_rfc3339(text.trim())
        .ok()?
        .timestamp();
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(u64::try_from(seconds).ok()?))
}

/// `Code: message` from an XML or JSON error body, or the bare status.
fn refusal(status: u16, body: &str) -> String {
    let (code, message) = if let Ok(document) = roxmltree::Document::parse(body) {
        (xml_text(&document, "Code"), xml_text(&document, "Message"))
    } else if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let field = |name: &str| Some(value.get(name)?.as_str()?.to_string());
        // `com.amazonaws.redshiftserverless#ValidationException`.
        let code =
            field("__type").map(|name| name.rsplit('#').next().unwrap_or_default().to_string());
        (code, field("message").or_else(|| field("Message")))
    } else {
        (None, None)
    };
    match (code, message) {
        (Some(code), Some(message)) => format!("{code}: {message}"),
        (Some(text), None) | (None, Some(text)) => text,
        (None, None) => format!("HTTP {status}"),
    }
}

/// Sign and send one request to `url`, which is the request's own address
/// except in tests. It is not retried: the caller decides.
async fn send(
    url: &str,
    request: &CredentialRequest,
    target: &Target,
    identity: &Credentials,
) -> Result<RedshiftCredentials, RedshiftAuthError> {
    let unreachable =
        |error: reqwest::Error| RedshiftAuthError::Unreachable(error.without_url().to_string());
    let signed = aws::sign_api_request(
        ApiRequest {
            method: "POST",
            url: &request.url,
            headers: &request.headers,
            body: request.body.as_bytes(),
            service: request.service,
            region: &request.region,
        },
        identity,
        SystemTime::now(),
    )?;
    let _ = rustls::crypto::ring::default_provider().install_default();
    let client = reqwest::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        // A redirect would carry the signed request to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(unreachable)?;
    let mut post = client.post(url).body(request.body.clone());
    for (name, value) in &request.headers {
        post = post.header(*name, *value);
    }
    for (name, value) in &signed {
        post = post.header(name, value);
    }
    let mut response = post.send().await.map_err(unreachable)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unreachable)? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE_BYTES {
            return Err(RedshiftAuthError::Malformed("it is too long"));
        }
    }
    decode_response(target, status, &String::from_utf8_lossy(&body))
}

/// One login per identity. The lock is held while a request is in flight, so
/// a second connect waits for its answer instead of sending another.
type Slot = Arc<tokio::sync::Mutex<Option<RedshiftCredentials>>>;

fn slot(key: &str) -> Slot {
    static SLOTS: OnceLock<Mutex<HashMap<String, Slot>>> = OnceLock::new();
    SLOTS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(key.to_string())
        .or_default()
        .clone()
}

/// A login from memory, the OS credential store or `mint`, in that order.
async fn cached_or<F, Minted>(
    service: &str,
    key: &str,
    mint: F,
) -> Result<RedshiftCredentials, RedshiftAuthError>
where
    F: FnOnce() -> Minted,
    Minted: Future<Output = Result<RedshiftCredentials, RedshiftAuthError>>,
{
    let slot = slot(key);
    let mut held = slot.lock().await;
    if let Some(credentials) = held.as_ref().filter(|c| c.is_fresh(SystemTime::now())) {
        return Ok(credentials.clone());
    }
    if let Some(credentials) = keyring_read(service, key)
        .await
        .filter(|c| c.is_fresh(SystemTime::now()))
    {
        *held = Some(credentials.clone());
        return Ok(credentials);
    }
    let credentials = mint().await?;
    *held = Some(credentials.clone());
    keyring_write(service, key, credentials.encode()).await;
    Ok(credentials)
}

/// The credential store can block on a prompt or a system service, so it is
/// never called on an async worker. It is a cache: a failure costs one more
/// request and nothing else.
async fn keyring_read(service: &str, key: &str) -> Option<RedshiftCredentials> {
    let (service, key) = (service.to_string(), key.to_string());
    tokio::task::spawn_blocking(move || {
        match keyring::Entry::new(&service, &key).and_then(|entry| entry.get_password()) {
            Ok(text) => RedshiftCredentials::decode(&text),
            Err(keyring::Error::NoEntry) => None,
            Err(error) => {
                tracing::debug!(%error, "redshift login could not be read from the credential store");
                None
            }
        }
    })
    .await
    .ok()
    .flatten()
}

async fn keyring_write(service: &str, key: &str, text: String) {
    let (service, key) = (service.to_string(), key.to_string());
    let _ = tokio::task::spawn_blocking(move || {
        let written =
            keyring::Entry::new(&service, &key).and_then(|entry| entry.set_password(&text));
        if let Err(error) = written {
            tracing::debug!(%error, "redshift login could not be kept in the credential store");
        }
    })
    .await;
}

async fn keyring_delete(service: &str, key: &str) {
    let (service, key) = (service.to_string(), key.to_string());
    let _ = tokio::task::spawn_blocking(move || {
        let _ = keyring::Entry::new(&service, &key).and_then(|entry| entry.delete_credential());
    })
    .await;
}

/// What the login was issued for. The AWS identity is part of it: the named
/// profile, or the access key or profile the environment selects.
fn cache_key(
    endpoint: &Endpoint,
    database: &str,
    db_user: &str,
    aws_profile: Option<&str>,
    environment: impl Fn(&str) -> Option<String>,
) -> String {
    let (kind, name) = match &endpoint.target {
        Target::Provisioned { cluster_id } => ("provisioned", cluster_id),
        Target::Serverless { workgroup } => ("serverless", workgroup),
    };
    let identity = match aws_profile {
        Some(profile) => format!("profile:{profile}"),
        None => ["AWS_ACCESS_KEY_ID", "AWS_PROFILE", "AWS_ROLE_ARN"]
            .iter()
            .map(|variable| environment(variable).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let mut hash = Sha256::new();
    for part in [
        kind,
        name.as_str(),
        endpoint.region.as_str(),
        database,
        db_user,
        identity.as_str(),
    ] {
        // Length first, so no two lists of parts hash alike.
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct SignIn {
    endpoint: Endpoint,
    database: String,
    db_user: String,
    aws_profile: Option<String>,
    key: String,
}

/// `Ok(None)` when the profile does not sign in with Redshift IAM.
fn sign_in(profile: &ConnectionProfile) -> Result<Option<SignIn>, RedshiftAuthError> {
    let AuthenticationType::Warehouse(WarehouseAuth::RedshiftIam {
        profile: aws_profile,
        db_user,
    }) = &profile.authentication
    else {
        return Ok(None);
    };
    let endpoint = resolve_endpoint(profile)?;
    let database = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_DATABASE)
        .to_string();
    let db_user = db_user.trim().to_string();
    let aws_profile = aws_profile
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    let key = cache_key(
        &endpoint,
        &database,
        &db_user,
        aws_profile.as_deref(),
        |name| std::env::var(name).ok(),
    );
    Ok(Some(SignIn {
        endpoint,
        database,
        db_user,
        aws_profile,
        key,
    }))
}

/// A temporary login for the profile, or `Ok(None)` when it signs in another
/// way. Safe to call from a background task.
pub async fn credentials_for_profile(
    profile: &ConnectionProfile,
) -> Result<Option<RedshiftCredentials>, RedshiftAuthError> {
    let Some(sign_in) = sign_in(profile)? else {
        return Ok(None);
    };
    let request = credential_request(&sign_in.endpoint, &sign_in.database, &sign_in.db_user)?;
    let credentials = cached_or(KEYRING_SERVICE, &sign_in.key, || async {
        let identity =
            aws::load_credentials(&sign_in.endpoint.region, sign_in.aws_profile.as_deref()).await?;
        send(&request.url, &request, &sign_in.endpoint.target, &identity).await
    })
    .await?;
    Ok(Some(credentials))
}

/// Put a temporary login on a runtime copy of the profile. Other profiles are
/// left alone.
pub async fn apply(profile: &mut ConnectionProfile) -> Result<(), RedshiftAuthError> {
    if let Some(credentials) = credentials_for_profile(profile).await? {
        profile.runtime_database_user = Some(credentials.user);
        profile.runtime_cloud_iam_token = Some(credentials.password);
    }
    Ok(())
}

/// Drop the stored login after the server refused it, so the next connect the
/// user asks for requests a new one. Do not reconnect from here: repeated
/// failures lock a Redshift account.
pub async fn forget_credentials(profile: &ConnectionProfile) {
    if let Ok(Some(sign_in)) = sign_in(profile) {
        *slot(&sign_in.key).lock().await = None;
        keyring_delete(KEYRING_SERVICE, &sign_in.key).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::warehouse::RedshiftSettings;
    use sqlly_core::{DatabaseType, SecretRef};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const PROVISIONED_HOST: &str = "Sales.abc123.us-east-2.redshift.amazonaws.com";
    const SERVERLESS_HOST: &str = "wg.123456789012.eu-west-1.redshift-serverless.amazonaws.com";

    const PROVISIONED_OK: &str = r#"<GetClusterCredentialsResponse xmlns="http://redshift.amazonaws.com/doc/2012-12-01/">
  <GetClusterCredentialsResult>
    <DbUser>IAM:adminuser</DbUser>
    <Expiration>2019-12-27T19:44:51.001Z</Expiration>
    <DbPassword>AMAFUyyuros/QjxPTtgz==</DbPassword>
  </GetClusterCredentialsResult>
  <ResponseMetadata><RequestId>404b34b9-28df-11ea-a940-1b28a85fd753</RequestId></ResponseMetadata>
</GetClusterCredentialsResponse>"#;
    const SERVERLESS_OK: &str = r#"{"dbPassword":"pa/ss==","dbUser":"IAMR:analyst","expiration":1577475891.5,"nextRefreshTime":1577475891.5}"#;
    const EXPIRED_XML: &str = r#"<ErrorResponse xmlns="http://redshift.amazonaws.com/doc/2012-12-01/"><Error><Type>Sender</Type><Code>ExpiredToken</Code><Message>The security token included in the request is expired</Message></Error><RequestId>1</RequestId></ErrorResponse>"#;
    const EXPIRED_JSON: &str = r#"{"__type":"com.amazon.coral.service#ExpiredTokenException","message":"The security token included in the request is expired"}"#;

    fn profile(host: &str, deployment: RedshiftDeployment, db_user: &str) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("rs", host, "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Redshift;
        profile.database = None;
        profile.warehouse = Some(WarehouseSettings::Redshift(RedshiftSettings {
            deployment,
            region: None,
        }));
        profile.authentication = AuthenticationType::Warehouse(WarehouseAuth::RedshiftIam {
            profile: None,
            db_user: db_user.into(),
        });
        profile
    }

    fn provisioned() -> Target {
        Target::Provisioned {
            cluster_id: "sales".into(),
        }
    }

    fn serverless() -> Target {
        Target::Serverless {
            workgroup: "wg".into(),
        }
    }

    fn identity() -> Credentials {
        Credentials::new(
            "AKIDEXAMPLE",
            "secret",
            Some("session".into()),
            None,
            "test",
        )
    }

    #[test]
    fn the_host_names_the_deployment() {
        let resolve = |host| resolve_endpoint(&profile(host, RedshiftDeployment::Detect, ""));
        let found = resolve(PROVISIONED_HOST).unwrap();
        assert_eq!(found.target, provisioned());
        assert_eq!(found.region, "us-east-2");
        let found = resolve(SERVERLESS_HOST).unwrap();
        assert_eq!(found.target, serverless());
        assert_eq!(found.region, "eu-west-1");
        let found = resolve("c.x.cn-north-1.redshift.amazonaws.com.cn").unwrap();
        assert_eq!(found.region, "cn-north-1");
        for unclear in [
            "app-endpoint-abc.xyz.us-east-1.redshift.amazonaws.com",
            "redshift.example.com",
        ] {
            assert!(
                matches!(resolve(unclear), Err(RedshiftAuthError::UnknownTarget(_))),
                "{unclear}"
            );
        }
    }

    #[test]
    fn settings_win_over_the_host_and_a_bad_region_is_refused() {
        let mut custom = profile(
            "app-endpoint-abc.xyz.us-east-1.redshift.amazonaws.com",
            RedshiftDeployment::Provisioned {
                cluster_id: " sales ".into(),
            },
            "",
        );
        let found = resolve_endpoint(&custom).unwrap();
        assert_eq!(found.target, provisioned());
        assert_eq!(found.region, "us-east-1");
        for bad in ["evil.test/x-", "us-east-1.evil", "US-EAST-1", "useast"] {
            custom.warehouse = Some(WarehouseSettings::Redshift(RedshiftSettings {
                deployment: RedshiftDeployment::Provisioned {
                    cluster_id: "sales".into(),
                },
                region: Some(bad.into()),
            }));
            assert!(
                matches!(resolve_endpoint(&custom), Err(RedshiftAuthError::Region)),
                "{bad}"
            );
        }
    }

    #[test]
    fn requests_have_the_documented_shape() {
        let endpoint = |target| Endpoint {
            target,
            region: "us-east-2".into(),
        };
        let request = credential_request(&endpoint(provisioned()), "dev", "").unwrap();
        assert_eq!(request.url, "https://redshift.us-east-2.amazonaws.com/");
        assert!(request.body.contains("Action=GetClusterCredentialsWithIAM"));
        assert!(!request.body.contains("DbUser"));

        let request = credential_request(&endpoint(provisioned()), "d&x", "a@b").unwrap();
        assert!(
            request
                .body
                .contains("Action=GetClusterCredentials&DbUser=a%40b")
        );
        assert!(request.body.contains("DbName=d%26x"));
        assert!(request.body.contains("AutoCreate=false"));

        let request = credential_request(&endpoint(serverless()), "dev", "").unwrap();
        assert_eq!(
            request.url,
            "https://redshift-serverless.us-east-2.amazonaws.com/"
        );
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(body["workgroupName"], "wg");
        assert_eq!(body["durationSeconds"], 3600);
        assert!(matches!(
            credential_request(&endpoint(serverless()), "dev", "ann"),
            Err(RedshiftAuthError::ServerlessUser)
        ));
    }

    #[test]
    fn documented_answers_are_read() {
        let login = decode_response(&provisioned(), 200, PROVISIONED_OK).unwrap();
        assert_eq!(login.user, "IAM:adminuser");
        assert_eq!(login.password, "AMAFUyyuros/QjxPTtgz==");
        let login = decode_response(&serverless(), 200, SERVERLESS_OK).unwrap();
        assert_eq!(login.user, "IAMR:analyst");
        assert_eq!(
            login.expires_at,
            SystemTime::UNIX_EPOCH + Duration::from_millis(1_577_475_891_500)
        );
        let text = r#"{"dbPassword":"p","dbUser":"u","expiration":"2019-12-27T19:44:51Z"}"#;
        assert!(decode_response(&serverless(), 200, text).is_ok());
    }

    #[test]
    fn broken_answers_are_errors_that_do_not_leak_the_password() {
        for (target, body) in [
            (provisioned(), &PROVISIONED_OK[..PROVISIONED_OK.len() - 40]),
            (provisioned(), "<a/>"),
            (provisioned(), ""),
            (serverless(), &SERVERLESS_OK[..60]),
            (serverless(), r#"{"dbUser":"u","dbPassword":"secretpw"}"#),
            (
                serverless(),
                r#"{"dbUser":"u","dbPassword":"","expiration":1}"#,
            ),
            (serverless(), "null"),
        ] {
            let error = decode_response(&target, 200, body).unwrap_err();
            assert!(matches!(error, RedshiftAuthError::Malformed(_)), "{body}");
            let text = error.to_string();
            assert!(!text.contains("AMAF") && !text.contains("secretpw"));
        }
        let login = decode_response(&provisioned(), 200, PROVISIONED_OK).unwrap();
        assert!(!format!("{login:?}").contains("AMAF"));
    }

    #[test]
    fn refusals_keep_the_code_and_the_message() {
        let text = |target, status, body| {
            decode_response(&target, status, body)
                .unwrap_err()
                .to_string()
        };
        let expired = text(provisioned(), 403, EXPIRED_XML);
        assert!(expired.contains("ExpiredToken: The security token"));
        let expired = text(serverless(), 400, EXPIRED_JSON);
        assert!(expired.contains("ExpiredTokenException: The security token"));
        assert!(text(serverless(), 503, "busy").contains("HTTP 503"));
    }

    /// Answers one request with `body`, cut to `sent` bytes, and returns the
    /// request it got.
    async fn serve(
        status: u16,
        body: &'static str,
        sent: usize,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let seen = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = socket.read(&mut chunk).await.unwrap();
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).to_string();
                let length = text
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")?
                            .trim()
                            .parse::<usize>()
                            .ok()
                    })
                    .unwrap_or(0);
                let complete = text
                    .split_once("\r\n\r\n")
                    .is_some_and(|(_, body)| body.len() >= length);
                if read == 0 || complete {
                    break;
                }
            }
            let head = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(&body.as_bytes()[..sent]).await.unwrap();
            socket.shutdown().await.unwrap();
            String::from_utf8_lossy(&request).to_string()
        });
        (url, seen)
    }

    #[tokio::test]
    async fn the_request_is_signed_and_the_answer_read() {
        let (url, seen) = serve(200, SERVERLESS_OK, SERVERLESS_OK.len()).await;
        let endpoint = Endpoint {
            target: serverless(),
            region: "eu-west-1".into(),
        };
        let request = credential_request(&endpoint, "dev", "").unwrap();
        let login = send(&url, &request, &endpoint.target, &identity())
            .await
            .unwrap();
        assert_eq!(login.user, "IAMR:analyst");
        let seen = seen.await.unwrap().to_ascii_lowercase();
        assert!(seen.contains("x-amz-target: redshiftserverless.getcredentials"));
        assert!(seen.contains("/eu-west-1/redshift-serverless/aws4_request"));
        assert!(seen.contains("x-amz-security-token: session"));
        assert!(seen.contains("\"workgroupname\":\"wg\""));
    }

    #[tokio::test]
    async fn an_expired_aws_session_and_a_cut_answer_are_errors() {
        let endpoint = Endpoint {
            target: provisioned(),
            region: "us-east-2".into(),
        };
        let request = credential_request(&endpoint, "dev", "").unwrap();
        let (url, _seen) = serve(403, EXPIRED_XML, EXPIRED_XML.len()).await;
        let error = send(&url, &request, &endpoint.target, &identity())
            .await
            .unwrap_err();
        assert!(matches!(error, RedshiftAuthError::Refused(_)), "{error}");
        let (url, _seen) = serve(200, PROVISIONED_OK, 120).await;
        let error = send(&url, &request, &endpoint.target, &identity())
            .await
            .unwrap_err();
        assert!(
            matches!(error, RedshiftAuthError::Unreachable(_)),
            "{error}"
        );
    }

    fn login(user: &str, lives: Duration) -> RedshiftCredentials {
        RedshiftCredentials {
            user: user.into(),
            password: "p".into(),
            expires_at: SystemTime::now() + lives,
        }
    }

    const HOUR: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn concurrent_connects_share_one_request() {
        keyring::mock::install();
        let calls = AtomicUsize::new(0);
        let connect = || {
            cached_or("SQLLY.redshift-iam.test", "single-flight", || async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok(login("one", HOUR))
            })
        };
        let (a, b, c) = tokio::join!(connect(), connect(), connect());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!([a, b, c].into_iter().all(|got| got.unwrap().user == "one"));
    }

    #[tokio::test]
    async fn a_login_about_to_expire_is_replaced_and_a_failure_is_not_kept() {
        keyring::mock::install();
        let service = "SQLLY.redshift-iam.test";
        let old = cached_or(service, "refresh", || async {
            Ok(login("old", Duration::from_secs(60)))
        })
        .await
        .unwrap();
        assert_eq!(old.user, "old");
        let failed = cached_or(service, "refresh", || async {
            Err(RedshiftAuthError::Refused("ExpiredToken".into()))
        })
        .await;
        assert!(failed.is_err());
        let new = cached_or(service, "refresh", || async { Ok(login("new", HOUR)) })
            .await
            .unwrap();
        assert_eq!(new.user, "new");
    }

    #[tokio::test]
    async fn a_stored_login_survives_a_restart() {
        keyring::mock::install();
        let service = "SQLLY.redshift-iam.test";
        keyring_write(service, "restart", login("kept", HOUR).encode()).await;
        let found = cached_or(service, "restart", || async {
            Err(RedshiftAuthError::Malformed("should not be asked"))
        })
        .await
        .unwrap();
        assert_eq!(found.user, "kept");
        keyring_delete(service, "restart").await;
        assert_eq!(keyring_read(service, "restart").await, None);
        assert_eq!(RedshiftCredentials::decode("{\"user\":\"u\"}"), None);
    }

    #[test]
    fn the_cache_key_separates_identities() {
        let endpoint = Endpoint {
            target: provisioned(),
            region: "us-east-2".into(),
        };
        let key = |database: &str, user: &str, aws: Option<&str>, access_key: &str| {
            cache_key(&endpoint, database, user, aws, |name| {
                (name == "AWS_ACCESS_KEY_ID").then(|| access_key.to_string())
            })
        };
        let keys = [
            key("dev", "", None, "A"),
            key("dev", "", None, "B"),
            key("dev", "", Some("work"), "A"),
            key("dev", "ann", None, "A"),
            key("sales", "", None, "A"),
        ];
        let unique: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(unique.len(), keys.len());
        assert_eq!(key("dev", "", None, "A"), keys[0]);
    }

    #[tokio::test]
    async fn other_sign_ins_are_left_alone() {
        let mut profile =
            ConnectionProfile::sql_login("rs", PROVISIONED_HOST, "u", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Redshift;
        apply(&mut profile).await.unwrap();
        assert_eq!(profile.runtime_cloud_iam_token, None);
        assert_eq!(profile.runtime_database_user, None);
    }
}

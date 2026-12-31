//! Microsoft Entra sign-ins for Azure Data Explorer that need no browser: the
//! Azure CLI's account, a managed identity, and a service principal with a
//! secret or a certificate.
//!
//! A token is asked for one cluster's own audience, at the login service of
//! the cloud that cluster lives in, and kept in memory until shortly before it
//! ends, so a query does not sign in again. Nothing is written to disk.
//!
//! No request here follows a redirect, and no error repeats a request or an
//! answer that could hold a secret.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rsa::pkcs8::{DecodePrivateKey, EncodePublicKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlly_core::kusto_endpoint::{is_client_id, is_tenant};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DisplayMessage, KustoEndpoint, SecretRef, StudioError,
    WarehouseAuth,
};
use sqlly_engines::kusto::proxy::ClusterProxy;

use super::CloudToken;

/// A token is replaced this long before it ends, so it outlives the calls it
/// is handed to.
const REFRESH_EARLY: Duration = Duration::from_secs(5 * 60);
/// The Azure CLI promises only five more minutes and keeps its own cache, so
/// its tokens are used nearly to their end.
const REFRESH_CLI_EARLY: Duration = Duration::from_secs(60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// The metadata address answers at once on Azure and never elsewhere.
const METADATA_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CLI_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REPLY_BYTES: usize = 1024 * 1024;
const MAX_CERTIFICATE_BYTES: u64 = 1024 * 1024;
/// What the Azure Arc agent writes is far smaller.
const MAX_ARC_KEY_BYTES: u64 = 4096;
const ASSERTION_LIFETIME: Duration = Duration::from_secs(10 * 60);
const METADATA_URL: &str = "http://169.254.169.254/metadata/identity/oauth2/token";
/// Azure asks callers to try again after 404, 410, 429 and 5xx.
const METADATA_RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AzureAuthError {
    #[error("Enter the tenant as its ID or a domain name.")]
    Tenant,
    #[error("Enter the application (client) ID of the service principal.")]
    ClientId,
    #[error("Enter the client secret of the service principal.")]
    SecretMissing,
    #[error("The certificate file cannot be used: {0}")]
    Certificate(String),
    #[error(
        "SQLLY could not find the Azure CLI (az). Install it and run az login, or choose another sign-in."
    )]
    CliMissing,
    #[error("The Azure CLI did not give SQLLY a token: {0}")]
    CliRefused(String),
    #[error(
        "This computer has no managed identity. It works only on an Azure machine or service that has one."
    )]
    NoManagedIdentity,
    #[error("The managed identity did not get a token: {0}")]
    ManagedIdentityRefused(String),
    #[error("Microsoft Entra refused the sign-in: {0}")]
    Refused(String),
    #[error("SQLLY could not reach the Microsoft Entra sign-in service: {0}")]
    Unreachable(String),
}

impl AzureAuthError {
    pub fn message(&self) -> DisplayMessage {
        let (key, detail) = match self {
            Self::Tenant => ("services.cloud_auth.errors.azure_tenant", None),
            Self::ClientId => ("services.cloud_auth.errors.azure_client_id", None),
            Self::SecretMissing => ("services.cloud_auth.errors.azure_secret_missing", None),
            Self::Certificate(detail) => {
                ("services.cloud_auth.errors.azure_certificate", Some(detail))
            }
            Self::CliMissing => ("services.cloud_auth.errors.azure_cli_missing", None),
            Self::CliRefused(detail) => {
                ("services.cloud_auth.errors.azure_cli_refused", Some(detail))
            }
            Self::NoManagedIdentity => {
                ("services.cloud_auth.errors.azure_no_managed_identity", None)
            }
            Self::ManagedIdentityRefused(detail) => (
                "services.cloud_auth.errors.azure_managed_identity_refused",
                Some(detail),
            ),
            Self::Refused(detail) => ("services.cloud_auth.errors.azure_refused", Some(detail)),
            Self::Unreachable(detail) => {
                ("services.cloud_auth.errors.azure_unreachable", Some(detail))
            }
        };
        let message = DisplayMessage::new(key, self.to_string());
        match detail {
            Some(detail) => message.with_arg("detail", detail.as_str()),
            None => message,
        }
    }

    pub fn into_studio(self) -> StudioError {
        StudioError::AuthenticationMessage(self.message())
    }
}

type Result<T> = std::result::Result<T, AzureAuthError>;

/// The token `profile` signs in to its cluster with, from memory while it
/// lasts. `None` for a sign-in that is not one of these, and for a local
/// emulator.
pub async fn token_for_profile(profile: &ConnectionProfile) -> Result<Option<CloudToken>> {
    shared().token_for(profile, Audience::Cluster).await
}

/// A token for Azure Resource Manager in the cloud `profile`'s address lives
/// in, for the same sign-in. `None` as for [`token_for_profile`], and for a
/// cloud whose management host is not documented. Send it only to
/// [`sqlly_core::kusto_endpoint::KustoCloud::management_host`].
pub async fn management_token_for_profile(
    profile: &ConnectionProfile,
) -> Result<Option<CloudToken>> {
    shared().token_for(profile, Audience::Management).await
}

fn shared() -> &'static Azure {
    static SHARED: OnceLock<Azure> = OnceLock::new();
    SHARED.get_or_init(|| Azure::new(Surroundings::of_this_machine()))
}

/// What a token is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Audience {
    /// The cluster the connection names.
    Cluster,
    /// Azure Resource Manager in that cluster's cloud.
    Management,
}

/// Where a managed identity token comes from on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
enum IdentitySource {
    /// A virtual machine's metadata service.
    Machine { url: String },
    /// App Service, Functions, Container Apps: an address and a header value.
    Service { url: String, header: String },
    /// An Azure Arc machine, whose agent proves the caller can read a file.
    Arc { url: String },
}

impl IdentitySource {
    fn from_environment(lookup: impl Fn(&str) -> Option<String>) -> IdentitySource {
        let set = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        match (set("IDENTITY_ENDPOINT"), set("IDENTITY_HEADER")) {
            (Some(url), Some(header)) => IdentitySource::Service { url, header },
            (Some(url), None) if is_this_machine(&url) => IdentitySource::Arc { url },
            _ => IdentitySource::Machine {
                url: METADATA_URL.to_string(),
            },
        }
    }
}

fn is_this_machine(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]"))
}

/// Everything outside this process a sign-in reads, so tests can replace it.
struct Surroundings {
    /// Replaces every cloud's login service.
    authority: Option<String>,
    identity: IdentitySource,
    cli: Option<PathBuf>,
    arc_keys: Vec<PathBuf>,
    retries: Vec<Duration>,
}

impl Surroundings {
    fn of_this_machine() -> Self {
        Self {
            authority: None,
            identity: IdentitySource::from_environment(|name| std::env::var(name).ok()),
            cli: None,
            arc_keys: arc_key_dirs(),
            retries: METADATA_RETRIES.to_vec(),
        }
    }
}

/// Where the Azure Arc agent keeps its proof files, the only places SQLLY
/// reads one from. Same list as Microsoft's identity SDKs.
fn arc_key_dirs() -> Vec<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("ProgramData")
            .map(|root| {
                Path::new(&root)
                    .join("AzureConnectedMachineAgent")
                    .join("Tokens")
            })
            .into_iter()
            .collect()
    } else {
        vec![PathBuf::from("/var/opt/azcmagent/tokens")]
    }
}

type Slot = Arc<tokio::sync::Mutex<Option<CloudToken>>>;

struct Azure {
    around: Surroundings,
    /// One slot per identity and cluster. Holding it keeps ten catalog reads
    /// from asking for ten tokens.
    slots: Mutex<HashMap<String, Slot>>,
}

/// One sign-in, with its secrets resolved: deliberately without `Debug`.
struct Request {
    /// What makes two sign-ins the same, digested because it covers secrets.
    key: String,
    /// `https://<cluster>`, or the cloud's management address.
    resource: String,
    authority: String,
    proxy: Option<ClusterProxy>,
    auth: WarehouseAuth,
    secret: String,
}

impl Azure {
    fn new(around: Surroundings) -> Self {
        Self {
            around,
            slots: Mutex::default(),
        }
    }

    async fn token_for(
        &self,
        profile: &ConnectionProfile,
        audience: Audience,
    ) -> Result<Option<CloudToken>> {
        let AuthenticationType::Warehouse(auth) = &profile.authentication else {
            return Ok(None);
        };
        if auth.azure_identity().is_none() {
            return Ok(None);
        }
        // Nothing is minted for an address that may not receive a token.
        let Some((resource, cloud)) =
            KustoEndpoint::parse(&profile.server)
                .ok()
                .and_then(|endpoint| {
                    let cloud = endpoint.cloud()?;
                    let resource = match audience {
                        Audience::Cluster => endpoint.token_resource()?,
                        Audience::Management => format!("https://{}", cloud.management_host()?),
                    };
                    Some((resource, cloud))
                })
        else {
            return Ok(None);
        };
        check_identity(auth)?;
        let authority = match &self.around.authority {
            Some(authority) => authority.clone(),
            None => cloud.login_authority().to_string(),
        };
        let request = prepare(profile.clone(), auth.clone(), resource, authority).await?;
        let early = match &request.auth {
            WarehouseAuth::AzureCli { .. } => REFRESH_CLI_EARLY,
            _ => REFRESH_EARLY,
        };
        let slot = {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Arc::clone(slots.entry(request.key.clone()).or_default())
        };
        let mut held = slot.lock().await;
        if let Some(token) = held.as_ref().filter(|token| token.is_fresh(early)) {
            return Ok(Some(token.clone()));
        }
        let token = self.mint(&request).await?;
        *held = Some(token.clone());
        Ok(Some(token))
    }

    async fn mint(&self, request: &Request) -> Result<CloudToken> {
        match &request.auth {
            WarehouseAuth::AzureCli { tenant } => {
                let program = match &self.around.cli {
                    Some(program) => program.clone(),
                    None => find_cli().ok_or(AzureAuthError::CliMissing)?,
                };
                cli_token(&program, &request.resource, tenant.trim()).await
            }
            WarehouseAuth::AzureManagedIdentity { client_id } => {
                self.managed_identity_token(&request.resource, client_id.trim())
                    .await
            }
            WarehouseAuth::AzureServicePrincipal {
                tenant, client_id, ..
            } => {
                if request.secret.is_empty() {
                    return Err(AzureAuthError::SecretMissing);
                }
                self.application_token(
                    request,
                    tenant.trim(),
                    client_id.trim(),
                    &[("client_secret", request.secret.as_str())],
                )
                .await
            }
            WarehouseAuth::AzureServicePrincipalCertificate {
                tenant,
                client_id,
                path,
                ..
            } => {
                let url = token_url(&request.authority, tenant.trim());
                let (path, passphrase) = (path.clone(), request.secret.clone());
                let client = client_id.trim().to_string();
                let assertion = blocking(move || {
                    let pem = read_small(&path, MAX_CERTIFICATE_BYTES)
                        .map_err(AzureAuthError::Certificate)?;
                    certificate_assertion(&pem, &passphrase, &client, &url, SystemTime::now())
                        .map_err(AzureAuthError::Certificate)
                })
                .await??;
                self.application_token(
                    request,
                    tenant.trim(),
                    client_id.trim(),
                    &[
                        (
                            "client_assertion_type",
                            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer",
                        ),
                        ("client_assertion", assertion.as_str()),
                    ],
                )
                .await
            }
            // `token` lets only the Azure sign-ins through.
            _ => Err(AzureAuthError::ClientId),
        }
    }

    async fn application_token(
        &self,
        request: &Request,
        tenant: &str,
        client_id: &str,
        proof: &[(&str, &str)],
    ) -> Result<CloudToken> {
        let scope = format!("{}/.default", request.resource);
        let body = {
            let mut body = url::form_urlencoded::Serializer::new(String::new());
            body.append_pair("grant_type", "client_credentials")
                .append_pair("client_id", client_id)
                .append_pair("scope", &scope)
                .extend_pairs(proof);
            body.finish()
        };
        let mut builder = client_builder().timeout(HTTP_TIMEOUT);
        if self.around.authority.is_some() {
            builder = builder.no_proxy();
        } else if let Some(proxy) = &request.proxy {
            builder = proxy
                .apply(builder)
                .map_err(|error| AzureAuthError::Unreachable(error.to_string()))?;
        }
        let http = builder.build().map_err(unreachable)?;
        let (status, answer) = send(
            http.post(token_url(&request.authority, tenant))
                .header(
                    reqwest::header::CONTENT_TYPE,
                    "application/x-www-form-urlencoded",
                )
                .header(reqwest::header::ACCEPT, "application/json")
                .body(body),
        )
        .await
        .map_err(unreachable)?;
        if (200..300).contains(&status)
            && let Some(token) = access_token(&answer, SystemTime::now())
        {
            return Ok(token);
        }
        Err(AzureAuthError::Refused(service_reason(status, &answer)))
    }

    async fn managed_identity_token(&self, resource: &str, client_id: &str) -> Result<CloudToken> {
        // Metadata addresses are on this machine: never through a proxy.
        let http = client_builder()
            .no_proxy()
            .connect_timeout(METADATA_CONNECT_TIMEOUT)
            .timeout(HTTP_TIMEOUT)
            .build()
            .map_err(unreachable)?;
        let identity = &self.around.identity;
        let (address, version) = match identity {
            IdentitySource::Machine { url } => (url, "2018-02-01"),
            IdentitySource::Service { url, .. } => (url, "2019-08-01"),
            IdentitySource::Arc { url } => (url, "2019-11-01"),
        };
        if matches!(identity, IdentitySource::Arc { .. }) && !client_id.is_empty() {
            return Err(AzureAuthError::ManagedIdentityRefused(
                "an Azure Arc machine has only a system-assigned identity".to_string(),
            ));
        }
        let mut url = url::Url::parse(address)
            .map_err(|error| AzureAuthError::ManagedIdentityRefused(error.to_string()))?;
        url.query_pairs_mut()
            .append_pair("api-version", version)
            .append_pair("resource", resource);
        if !client_id.is_empty() {
            url.query_pairs_mut().append_pair("client_id", client_id);
        }
        let ask = |proof: Option<&str>| {
            let request = http.get(url.as_str());
            let request = match identity {
                IdentitySource::Service { header, .. } => {
                    request.header("X-IDENTITY-HEADER", header.as_str())
                }
                _ => request.header("Metadata", "true"),
            };
            match proof {
                Some(proof) => {
                    request.header(reqwest::header::AUTHORIZATION, format!("Basic {proof}"))
                }
                None => request,
            }
        };
        let proof = match identity {
            IdentitySource::Arc { .. } => Some(self.arc_proof(ask(None)).await?),
            _ => None,
        };
        let mut waits = self.around.retries.iter();
        loop {
            let (status, answer) = send(ask(proof.as_deref())).await.map_err(|error| {
                if error.is_connect() || error.is_timeout() {
                    AzureAuthError::NoManagedIdentity
                } else {
                    AzureAuthError::ManagedIdentityRefused(error.without_url().to_string())
                }
            })?;
            if (200..300).contains(&status)
                && let Some(token) = access_token(&answer, SystemTime::now())
            {
                return Ok(token);
            }
            let again = matches!(status, 404 | 410 | 429) || status >= 500;
            match waits.next() {
                Some(wait) if again => tokio::time::sleep(*wait).await,
                _ => {
                    return Err(AzureAuthError::ManagedIdentityRefused(service_reason(
                        status, &answer,
                    )));
                }
            }
        }
    }

    /// The Arc agent answers the first request with the name of a file only
    /// privileged users can read; its contents prove who is asking.
    async fn arc_proof(&self, request: reqwest::RequestBuilder) -> Result<String> {
        let refused = |detail: &str| AzureAuthError::ManagedIdentityRefused(detail.to_string());
        let response = request
            .send()
            .await
            .map_err(|_| AzureAuthError::NoManagedIdentity)?;
        let challenge = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once("realm="))
            .map(|(_, path)| PathBuf::from(path.trim().trim_matches('"')))
            .ok_or_else(|| refused("the Azure Arc agent did not name its key file"))?;
        let in_place = challenge.extension().is_some_and(|e| e == "key")
            && challenge
                .parent()
                .is_some_and(|parent| self.around.arc_keys.iter().any(|dir| dir == parent));
        if !in_place {
            return Err(refused(
                "the Azure Arc agent named a key file outside its own folder",
            ));
        }
        blocking(move || read_small(&challenge, MAX_ARC_KEY_BYTES))
            .await?
            .map_err(|error| {
                refused(&format!(
                    "SQLLY may not read the Azure Arc key file: {error}"
                ))
            })
    }
}

/// Refuse what cannot be a sign-in before it becomes part of an address or a
/// command line.
fn check_identity(auth: &WarehouseAuth) -> Result<()> {
    match auth {
        WarehouseAuth::AzureCli { tenant } => {
            if !tenant.trim().is_empty() && !is_tenant(tenant) {
                return Err(AzureAuthError::Tenant);
            }
        }
        WarehouseAuth::AzureManagedIdentity { client_id } => {
            if !client_id.trim().is_empty() && !is_client_id(client_id) {
                return Err(AzureAuthError::ClientId);
            }
        }
        WarehouseAuth::AzureServicePrincipal {
            tenant, client_id, ..
        }
        | WarehouseAuth::AzureServicePrincipalCertificate {
            tenant, client_id, ..
        } => {
            if !is_tenant(tenant) {
                return Err(AzureAuthError::Tenant);
            }
            if !is_client_id(client_id) {
                return Err(AzureAuthError::ClientId);
            }
        }
        _ => {}
    }
    Ok(())
}

fn token_url(authority: &str, tenant: &str) -> String {
    format!("{authority}/{tenant}/oauth2/v2.0/token")
}

/// Read the keyring, the certificate's age and the CLI's current account off
/// the async threads.
async fn prepare(
    profile: ConnectionProfile,
    auth: WarehouseAuth,
    resource: String,
    authority: String,
) -> Result<Request> {
    blocking(move || -> Result<Request> {
        let unusable = |error: StudioError| AzureAuthError::Refused(error.to_string());
        let secret = match auth.secret_ref() {
            Some(secret) => resolve(secret)?,
            None => String::new(),
        };
        let proxy = ClusterProxy::of(&profile).map_err(unusable)?;
        // A new certificate, or another `az login`, is another sign-in.
        let watched = match &auth {
            WarehouseAuth::AzureServicePrincipalCertificate { path, .. } => Some(path.clone()),
            WarehouseAuth::AzureCli { .. } => cli_account_file(),
            _ => None,
        };
        let changed = watched
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        let key = digest(&[
            &auth.azure_identity().unwrap_or_default(),
            &resource,
            &authority,
            &secret,
            &watched
                .as_deref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            &changed.to_string(),
            &proxy
                .as_ref()
                .map(ClusterProxy::fingerprint)
                .unwrap_or_default(),
        ]);
        Ok(Request {
            key,
            resource,
            authority,
            proxy,
            auth,
            secret,
        })
    })
    .await?
}

fn resolve(secret: &SecretRef) -> Result<String> {
    if secret.is_empty_in_memory() {
        return Ok(String::new());
    }
    secret
        .resolve()
        .map_err(|error| AzureAuthError::Refused(error.to_string()))
}

fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| AzureAuthError::Unreachable(error.to_string()))
}

fn client_builder() -> reqwest::ClientBuilder {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // A redirect would hand the secret to another host.
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none())
}

fn unreachable(error: reqwest::Error) -> AzureAuthError {
    AzureAuthError::Unreachable(error.without_url().to_string())
}

/// Send and read one answer; anything that is not JSON reads as null.
async fn send(
    request: reqwest::RequestBuilder,
) -> std::result::Result<(u16, Value), reqwest::Error> {
    let mut response = request.send().await?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_REPLY_BYTES {
            return Ok((status, Value::Null));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, serde_json::from_slice(&body).unwrap_or_default()))
}

/// Entra's own words, first line only: the rest is trace ids.
fn service_reason(status: u16, answer: &Value) -> String {
    ["error_description", "message", "error"]
        .iter()
        .filter_map(|name| answer[*name].as_str())
        .filter_map(|text| text.lines().next())
        .map(str::trim)
        .find(|text| !text.is_empty())
        .map(clip)
        .unwrap_or_else(|| format!("HTTP {status}"))
}

fn clip(text: &str) -> String {
    text.chars().take(400).collect()
}

/// Entra sends lifetimes as numbers, the metadata services as text.
fn seconds(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

fn access_token(answer: &Value, now: SystemTime) -> Option<CloudToken> {
    let value = answer["access_token"]
        .as_str()
        .or_else(|| answer["accessToken"].as_str())
        .filter(|token| !token.is_empty())?
        .to_string();
    let expires_at = match (
        seconds(&answer["expires_in"]),
        seconds(&answer["expires_on"]),
    ) {
        (Some(left), _) => now.checked_add(Duration::from_secs(left)),
        (None, Some(at)) => UNIX_EPOCH.checked_add(Duration::from_secs(at)),
        // Without a lifetime the token is used once and not trusted later.
        (None, None) => None,
    };
    Some(CloudToken {
        value,
        expires_at: expires_at.unwrap_or(now),
    })
}

fn read_small(path: &Path, limit: u64) -> std::result::Result<String, String> {
    use std::io::Read as _;
    let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
    let mut text = String::new();
    file.take(limit + 1)
        .read_to_string(&mut text)
        .map_err(|_| "it is not a text (PEM) file".to_string())?;
    if text.len() as u64 > limit {
        return Err("it is too large".to_string());
    }
    Ok(text)
}

/// The PEM blocks of `text` as (label, whole block).
fn pem_blocks(text: &str) -> Vec<(&str, &str)> {
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("-----BEGIN ") {
        let block = &rest[start..];
        let Some(label) = block["-----BEGIN ".len()..].split("-----").next() else {
            break;
        };
        let end = format!("-----END {label}-----");
        let Some(length) = block.find(&end).map(|at| at + end.len()) else {
            break;
        };
        blocks.push((label, &block[..length]));
        rest = &block[length..];
    }
    blocks
}

fn pem_bytes(label: &str, block: &str) -> Option<Vec<u8>> {
    let body: String = block
        .strip_prefix(&format!("-----BEGIN {label}-----"))?
        .strip_suffix(&format!("-----END {label}-----"))?
        .split_whitespace()
        .collect();
    STANDARD.decode(body).ok()
}

/// The signed statement Entra takes instead of a secret
/// (learn.microsoft.com/entra/identity-platform/certificate-credentials).
fn certificate_assertion(
    pem: &str,
    passphrase: &str,
    client_id: &str,
    audience: &str,
    now: SystemTime,
) -> std::result::Result<String, String> {
    let blocks = pem_blocks(pem);
    let (label, block) = blocks
        .iter()
        .find(|(label, _)| label.ends_with("PRIVATE KEY"))
        .ok_or("it holds no private key. Export the certificate with its key as PEM.")?;
    let key = match *label {
        "PRIVATE KEY" => rsa::PrivateKey::from_pkcs8_pem(block)
            .map_err(|error| format!("its key is not an RSA key ({error})"))?,
        "ENCRYPTED PRIVATE KEY" if passphrase.is_empty() => {
            return Err("its key is encrypted. Enter the passphrase.".to_string());
        }
        "ENCRYPTED PRIVATE KEY" => rsa::PrivateKey::from_pkcs8_encrypted_pem(block, passphrase)
            .map_err(|error| {
                format!("the passphrase is wrong or the encryption is not supported ({error})")
            })?,
        _ => {
            return Err(
                "its key is in an older format. Convert it with: openssl pkcs8 -topk8 -in key.pem"
                    .to_string(),
            );
        }
    };
    let public = key
        .to_public_key()
        .to_public_key_der()
        .map_err(|error| error.to_string())?;
    let public = public.as_bytes();
    let certificates: Vec<Vec<u8>> = blocks
        .iter()
        .filter(|(label, _)| *label == "CERTIFICATE")
        .filter_map(|(label, block)| pem_bytes(label, block))
        .collect();
    if certificates.is_empty() {
        return Err("it holds no certificate, only a key.".to_string());
    }
    // A file can hold the whole chain in any order; the right certificate is
    // the one that carries this key.
    let certificate = certificates
        .iter()
        .find(|der| der.windows(public.len()).any(|window| window == public))
        .ok_or("the certificate and the private key do not belong together.")?;
    let issued = now
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "this computer's clock is set before 1970".to_string())?
        .as_secs();
    let header = json!({
        "alg": "PS256",
        "typ": "JWT",
        "x5t#S256": URL_SAFE_NO_PAD.encode(Sha256::digest(certificate)),
    });
    let claims = json!({
        "aud": audience,
        "iss": client_id,
        "sub": client_id,
        "jti": uuid::Uuid::new_v4().to_string(),
        "nbf": issued,
        "iat": issued,
        "exp": issued + ASSERTION_LIFETIME.as_secs(),
    });
    let signed = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = key
        .pss_sign::<rsa::sha2::Sha256>(signed.as_bytes())
        .map_err(|error| error.to_string())?;
    Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

/// The CLI's list of signed-in accounts, rewritten by `az login`.
fn cli_account_file() -> Option<PathBuf> {
    let dir = std::env::var_os("AZURE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(dirs::home_dir()?.join(".azure")))?;
    Some(dir.join("azureProfile.json"))
}

/// The Azure CLI on this machine. An app started from the desktop does not
/// get the shell's PATH, so the usual install folders are looked in too.
fn find_cli() -> Option<PathBuf> {
    let name = if cfg!(windows) { "az.cmd" } else { "az" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if cfg!(windows) {
        for root in ["ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(root) {
                dirs.push(Path::new(&root).join(r"Microsoft SDKs\Azure\CLI2\wbin"));
            }
        }
    } else {
        dirs.extend(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from));
    }
    dirs.into_iter()
        // A relative entry would run whatever sits in the current folder.
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

async fn cli_token(program: &Path, resource: &str, tenant: &str) -> Result<CloudToken> {
    let mut command = tokio::process::Command::new(program);
    command.args([
        "account",
        "get-access-token",
        "--output",
        "json",
        "--resource",
        resource,
    ]);
    if !tenant.is_empty() {
        command.args(["--tenant", tenant]);
    }
    command
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    // CREATE_NO_WINDOW: no console flash.
    command.creation_flags(0x0800_0000);
    let output = tokio::time::timeout(CLI_TIMEOUT, command.output())
        .await
        .map_err(|_| AzureAuthError::CliRefused("it did not answer in time".to_string()))?
        .map_err(|error| AzureAuthError::CliRefused(error.to_string()))?;
    if output.status.success() {
        // Standard output holds the token: it is parsed and never repeated.
        let answer: Value = serde_json::from_slice(&output.stdout).unwrap_or_default();
        return access_token(&answer, SystemTime::now()).ok_or_else(|| {
            AzureAuthError::CliRefused("its answer was not understood".to_string())
        });
    }
    Err(AzureAuthError::CliRefused(cli_reason(
        &String::from_utf8_lossy(&output.stderr),
    )))
}

/// The line that says what went wrong, past the CLI's warnings.
fn cli_reason(stderr: &str) -> String {
    let lines = || {
        stderr
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
    };
    lines()
        .find_map(|line| line.strip_prefix("ERROR:"))
        .or_else(|| lines().next_back())
        .map(|line| clip(line.trim()))
        .unwrap_or_else(|| "run az login and try again".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const APP: &str = "11111111-2222-3333-4444-555555555555";
    const GOOD: &str = r#"{"access_token":"t1","expires_in":3600}"#;

    type Requests = Arc<Mutex<Vec<String>>>;

    /// Gives the scripted replies in order, then the last one for good.
    async fn server(replies: Vec<(u16, String, String)>) -> (String, Requests) {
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
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, length)| length.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        length <= body.len()
                    });
                    if complete || read == 0 {
                        break;
                    }
                }
                let turn = {
                    let mut log = log.lock().unwrap();
                    log.push(String::from_utf8_lossy(&request).into_owned());
                    log.len() - 1
                };
                let (status, headers, body) = &replies[turn.min(replies.len() - 1)];
                let reply = format!(
                    "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (url, seen)
    }

    fn reply(status: u16, body: &str) -> (u16, String, String) {
        (status, String::new(), body.to_string())
    }

    fn azure(change: impl FnOnce(&mut Surroundings)) -> Azure {
        let mut around = Surroundings {
            authority: None,
            identity: IdentitySource::Machine { url: String::new() },
            cli: None,
            arc_keys: Vec::new(),
            retries: vec![Duration::ZERO],
        };
        change(&mut around);
        Azure::new(around)
    }

    impl Azure {
        async fn token(&self, profile: &ConnectionProfile) -> Result<Option<CloudToken>> {
            self.token_for(profile, Audience::Cluster).await
        }
    }

    fn profile(server: &str, auth: WarehouseAuth) -> ConnectionProfile {
        let mut profile =
            ConnectionProfile::sql_login("adx", server, "", SecretRef::empty_in_memory());
        profile.database_type = DatabaseType::Kusto;
        profile.authentication = AuthenticationType::Warehouse(auth);
        profile
    }

    fn principal(secret: &str) -> WarehouseAuth {
        WarehouseAuth::AzureServicePrincipal {
            tenant: "contoso.example".into(),
            client_id: APP.into(),
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: secret.into(),
            },
        }
    }

    const CLUSTER: &str = "https://help.kusto.windows.net";

    #[tokio::test]
    async fn a_service_principal_asks_once_for_this_clusters_audience() {
        let (url, seen) = server(vec![reply(200, GOOD)]).await;
        let azure = azure(|around| around.authority = Some(url));
        let profile = profile(CLUSTER, principal("s3cret&=+"));
        for _ in 0..3 {
            let token = azure.token(&profile).await.unwrap().unwrap();
            assert_eq!(token.value, "t1");
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the token is kept between queries");
        assert!(seen[0].starts_with("POST /contoso.example/oauth2/v2.0/token "));
        assert!(seen[0].contains("grant_type=client_credentials"));
        assert!(seen[0].contains("scope=https%3A%2F%2Fhelp.kusto.windows.net%2F.default"));
        assert!(seen[0].contains("client_secret=s3cret%26%3D%2B"));
    }

    #[tokio::test]
    async fn a_management_token_is_for_the_connections_own_cloud() {
        for (server, audience) in [
            (
                "https://api.loganalytics.azure.com",
                "scope=https%3A%2F%2Fmanagement.azure.com%2F.default",
            ),
            (
                "https://api.loganalytics.us",
                "scope=https%3A%2F%2Fmanagement.usgovcloudapi.net%2F.default",
            ),
        ] {
            let (url, seen) = server_giving_a_token().await;
            let azure = azure(|around| around.authority = Some(url));
            let profile = profile(server, principal("s"));
            azure.token(&profile).await.unwrap();
            let token = azure.token_for(&profile, Audience::Management).await;
            assert!(token.unwrap().is_some(), "{server}");
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 2, "the two audiences share no token");
            assert!(seen[1].contains(audience), "{}", seen[1]);
        }
        // No documented management host, so nothing is asked for.
        let (url, seen) = server_giving_a_token().await;
        let azure = azure(|around| around.authority = Some(url));
        let french = profile("https://c.kusto.sovcloud-api.fr", principal("s"));
        let token = azure.token_for(&french, Audience::Management).await;
        assert!(token.unwrap().is_none());
        assert!(seen.lock().unwrap().is_empty());
    }

    async fn server_giving_a_token() -> (String, Requests) {
        server(vec![reply(200, GOOD)]).await
    }

    #[tokio::test]
    async fn another_secret_or_cluster_does_not_reuse_a_token() {
        let (url, seen) = server(vec![reply(200, GOOD)]).await;
        let azure = azure(|around| around.authority = Some(url));
        for profile in [
            profile(CLUSTER, principal("one")),
            profile(CLUSTER, principal("two")),
            profile("https://other.kusto.windows.net", principal("one")),
        ] {
            azure.token(&profile).await.unwrap();
        }
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn nothing_is_asked_for_an_address_that_may_not_get_a_token() {
        let (url, seen) = server(vec![reply(200, GOOD)]).await;
        let azure = azure(|around| around.authority = Some(url));
        for server in [
            "http://localhost:8080",
            "https://help.kusto.windows.net.evil.example",
            "http://help.kusto.windows.net",
        ] {
            let token = azure.token(&profile(server, principal("s"))).await.unwrap();
            assert!(token.is_none(), "{server}");
        }
        assert!(seen.lock().unwrap().is_empty());
    }

    // The secret is in the body, so following a redirect would hand it over.
    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (thief, stolen) = server(vec![reply(200, GOOD)]).await;
        let (url, _) = server(vec![(
            307,
            format!("Location: {thief}/\r\n"),
            String::new(),
        )])
        .await;
        let azure = azure(|around| around.authority = Some(url));
        let error = azure
            .token(&profile(CLUSTER, principal("s3cret")))
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("s3cret"));
        assert!(stolen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refusal_gives_entras_reason_without_the_secret() {
        let body = r#"{"error":"invalid_client","error_description":"AADSTS7000215: Invalid client secret provided.\r\nTrace ID: abc"}"#;
        let (url, _) = server(vec![reply(401, body)]).await;
        let azure = azure(|around| around.authority = Some(url));
        let error = azure
            .token(&profile(CLUSTER, principal("s3cret")))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            AzureAuthError::Refused("AADSTS7000215: Invalid client secret provided.".into())
        );
    }

    #[tokio::test]
    async fn a_machine_identity_is_asked_with_the_metadata_header() {
        let answer = r#"{"access_token":"m1","expires_in":"3599","expires_on":"1"}"#;
        let (url, seen) = server(vec![reply(429, "{}"), reply(200, answer)]).await;
        let azure = azure(|around| around.identity = IdentitySource::Machine { url });
        let auth = WarehouseAuth::AzureManagedIdentity {
            client_id: APP.into(),
        };
        let token = azure.token(&profile(CLUSTER, auth)).await.unwrap().unwrap();
        assert_eq!(token.value, "m1");
        assert!(token.is_fresh(REFRESH_EARLY), "text lifetimes are read");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "a busy service is asked again");
        assert!(seen[1].to_ascii_lowercase().contains("metadata: true"));
        assert!(seen[1].contains("resource=https%3A%2F%2Fhelp.kusto.windows.net"));
        assert!(seen[1].contains(&format!("client_id={APP}")));
    }

    #[tokio::test]
    async fn an_arc_key_is_read_only_from_the_agents_folder() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        for folder in [&dir, &elsewhere] {
            std::fs::write(folder.path().join("a.key"), "proof").unwrap();
        }
        let challenge = |folder: &Path| {
            (
                401,
                format!(
                    "WWW-Authenticate: Basic realm={}\r\n",
                    folder.join("a.key").display()
                ),
                String::new(),
            )
        };
        let system = || WarehouseAuth::AzureManagedIdentity {
            client_id: String::new(),
        };
        let (url, seen) = server(vec![challenge(dir.path()), reply(200, GOOD)]).await;
        let good = azure(|around| {
            around.identity = IdentitySource::Arc { url };
            around.arc_keys = vec![dir.path().to_path_buf()];
        });
        assert!(good.token(&profile(CLUSTER, system())).await.is_ok());
        assert!(seen.lock().unwrap()[1].contains("Basic proof"));

        let (url, seen) = server(vec![challenge(elsewhere.path()), reply(200, GOOD)]).await;
        let bad = azure(|around| {
            around.identity = IdentitySource::Arc { url };
            around.arc_keys = vec![dir.path().to_path_buf()];
        });
        assert!(bad.token(&profile(CLUSTER, system())).await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_environment_says_which_managed_identity_service_to_ask() {
        let from = |pairs: &[(&str, &str)]| {
            IdentitySource::from_environment(|name| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.to_string())
            })
        };
        assert!(matches!(from(&[]), IdentitySource::Machine { .. }));
        assert!(matches!(
            from(&[
                ("IDENTITY_ENDPOINT", "http://127.0.0.1:41/msi/token"),
                ("IDENTITY_HEADER", "h")
            ]),
            IdentitySource::Service { .. }
        ));
        assert!(matches!(
            from(&[(
                "IDENTITY_ENDPOINT",
                "http://localhost:40342/metadata/identity/oauth2/token"
            )]),
            IdentitySource::Arc { .. }
        ));
        assert!(matches!(
            from(&[("IDENTITY_ENDPOINT", "http://evil.example/token")]),
            IdentitySource::Machine { .. }
        ));
    }

    // These become part of a web address and a command line.
    #[test]
    fn hostile_tenants_and_client_ids_are_refused() {
        assert_eq!(
            check_identity(&WarehouseAuth::AzureCli {
                tenant: "--debug".into()
            }),
            Err(AzureAuthError::Tenant)
        );
        assert_eq!(
            check_identity(&WarehouseAuth::AzureManagedIdentity {
                client_id: "app&resource=x".into()
            }),
            Err(AzureAuthError::ClientId)
        );
    }

    #[test]
    fn the_cli_error_line_is_found_past_its_warnings() {
        assert_eq!(
            cli_reason("WARNING: old\nERROR: Please run 'az login' to setup account.\n"),
            "Please run 'az login' to setup account."
        );
        assert_eq!(cli_reason(""), "run az login and try again");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_is_asked_for_the_cluster_and_its_output_never_shows() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, text: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let args = dir.path().join("args");
        let good = script(
            "az",
            &format!(
                "echo \"$@\" > '{}'\necho '{{\"accessToken\":\"c1\",\"expires_on\":4102444800}}'",
                args.display()
            ),
        );
        let token = cli_token(&good, CLUSTER, "contoso.example").await.unwrap();
        assert_eq!(token.value, "c1");
        assert!(token.is_fresh(REFRESH_CLI_EARLY));
        let args = std::fs::read_to_string(args).unwrap();
        assert_eq!(
            args.trim(),
            "account get-access-token --output json --resource https://help.kusto.windows.net --tenant contoso.example"
        );
        let odd = script("odd", "echo 'accessToken: leaked'");
        let error = cli_token(&odd, CLUSTER, "").await.unwrap_err();
        assert!(!error.to_string().contains("leaked"));
    }

    #[test]
    fn the_assertion_names_the_certificate_that_holds_the_key() {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let key = rsa::PrivateKey::new(&mut rand::rng(), 1024).unwrap();
        let public = key.to_public_key().to_public_key_der().unwrap();
        // Not real certificates: only the key inside one is looked at.
        let wrap = |der: &[u8]| {
            format!(
                "-----BEGIN CERTIFICATE-----\r\n{}\r\n-----END CERTIFICATE-----\r\n",
                STANDARD.encode(der)
            )
        };
        let leaf = [b"head".as_slice(), public.as_bytes(), b"tail"].concat();
        let private = key.to_pkcs8_pem(LineEnding::LF).unwrap();
        let pem = format!("{}{}{}", wrap(b"issuer"), wrap(&leaf), private.as_str());
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let assertion = certificate_assertion(&pem, "", APP, "https://aud", now).unwrap();

        let (signed, signature) = assertion.rsplit_once('.').unwrap();
        let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
        key.to_public_key()
            .pss_verify::<rsa::sha2::Sha256>(signed.as_bytes(), &signature)
            .unwrap();
        let (header, claims) = signed.split_once('.').unwrap();
        let read = |part: &str| -> Value {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap()
        };
        assert_eq!(read(header)["alg"], "PS256");
        assert_eq!(
            read(header)["x5t#S256"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(&leaf))
        );
        assert_eq!(read(claims)["aud"], "https://aud");
        assert_eq!(read(claims)["exp"], 1_800_000_600u64);

        let strangers = format!("{}{}", wrap(b"issuer"), private.as_str());
        assert!(
            certificate_assertion(&strangers, "", APP, "a", now)
                .unwrap_err()
                .contains("belong together")
        );
    }

    #[test]
    fn a_certificate_file_is_explained_when_it_cannot_be_used() {
        let assertion = |pem: &str| certificate_assertion(pem, "", APP, "aud", SystemTime::now());
        assert!(assertion("nothing").unwrap_err().contains("private key"));
        let encrypted = concat!(
            "-----BEGIN ENCRYPTED ",
            "PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED ",
            "PRIVATE KEY-----"
        );
        assert!(assertion(encrypted).unwrap_err().contains("passphrase"));
        let old = concat!(
            "-----BEGIN RSA ",
            "PRIVATE KEY-----\nAAAA\n-----END RSA ",
            "PRIVATE KEY-----"
        );
        assert!(assertion(old).unwrap_err().contains("openssl"));
    }
}

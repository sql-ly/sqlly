use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::location::{ObjectStoreProvider, RemoteLocation};
use super::redact::Redactor;
use super::secret::SecretString;
use crate::error::{LanceError, Result};

/// How an object-store connection signs in. Secret values arrive already
/// resolved from the OS credential store and are dropped after connecting.
#[derive(Clone, Debug, Default)]
pub enum ObjectStoreCredentials {
    /// The provider's default identity chain: environment variables, shared
    /// config/profile files, SSO, web identity, container or instance
    /// metadata (AWS); environment, workload or managed identity (Azure);
    /// Application Default Credentials (GCS).
    #[default]
    Ambient,
    /// A named profile from the AWS shared config files.
    AwsProfile { profile: String },
    /// A static AWS access key, optionally with a session token.
    AwsAccessKey {
        access_key_id: String,
        secret_access_key: SecretString,
        session_token: Option<SecretString>,
    },
    /// The signed-in Azure CLI account (`az login`).
    AzureCli,
    /// An Azure storage account key.
    AzureAccountKey { account_key: SecretString },
    /// An Azure shared access signature (without the leading `?`).
    AzureSasToken { sas_token: SecretString },
    /// A Google service-account JSON key file on disk.
    GcsServiceAccountFile { path: PathBuf },
    /// A Google service-account JSON key held in the credential store.
    GcsServiceAccountKey { key_json: SecretString },
}

impl ObjectStoreCredentials {
    fn provider(&self) -> Option<ObjectStoreProvider> {
        match self {
            Self::Ambient => None,
            Self::AwsProfile { .. } | Self::AwsAccessKey { .. } => Some(ObjectStoreProvider::S3),
            Self::AzureCli | Self::AzureAccountKey { .. } | Self::AzureSasToken { .. } => {
                Some(ObjectStoreProvider::Azure)
            }
            Self::GcsServiceAccountFile { .. } | Self::GcsServiceAccountKey { .. } => {
                Some(ObjectStoreProvider::Gcs)
            }
        }
    }

    fn secrets(&self, gcs_service_account_contents: Option<String>) -> Vec<SecretString> {
        let mut raw = match self {
            Self::AwsAccessKey {
                secret_access_key,
                session_token,
                ..
            } => std::iter::once(secret_access_key.clone())
                .chain(session_token.clone())
                .collect(),
            Self::AzureAccountKey { account_key } => vec![account_key.clone()],
            Self::AzureSasToken { sas_token } => {
                let mut list = vec![sas_token.clone()];
                let trimmed = sas_token.expose().trim_start_matches('?');
                if trimmed != sas_token.expose() {
                    list.push(SecretString::new(trimmed));
                }
                list
            }
            Self::GcsServiceAccountKey { key_json } => {
                let mut list = vec![key_json.clone()];
                collect_gcs_key_secrets(key_json.expose(), &mut list);
                list
            }
            Self::GcsServiceAccountFile { .. } => {
                let mut list = Vec::new();
                if let Some(contents) = gcs_service_account_contents {
                    collect_gcs_key_secrets(&contents, &mut list);
                    list.push(SecretString::new(contents));
                }
                list
            }
            Self::Ambient | Self::AwsProfile { .. } | Self::AzureCli => Vec::new(),
        };
        expand_percent_encoded_secrets(&mut raw);
        raw
    }
}

/// Settings for an `s3://`, `az://`/`abfss://` or `gs://` connection.
#[derive(Clone, Debug, Default)]
pub struct ObjectStoreOptions {
    /// AWS region (S3). Optional for AWS when the profile or environment
    /// provides one; required by most S3-compatible services.
    pub region: Option<String>,
    /// Custom endpoint: an S3-compatible service (`https://minio.example:9000`)
    /// or an Azure/Azurite blob endpoint.
    pub endpoint: Option<String>,
    /// Allow a plain `http://` endpoint. Only honored when `endpoint` is an
    /// explicit `http://` URL (local emulators); never enables invalid TLS.
    pub allow_http: bool,
    /// Azure storage account name (required for `az://`).
    pub azure_account: Option<String>,
    pub credentials: ObjectStoreCredentials,
    /// Connect timeout applied to every object-store request.
    pub connect_timeout: Option<Duration>,
}

/// TLS settings for a managed LanceDB connection. Verification is always
/// on: a CA file adds a trust root, it never disables hostname checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagedTls {
    pub ca_file: Option<PathBuf>,
    pub client_cert_file: Option<PathBuf>,
    pub client_key_file: Option<PathBuf>,
}

/// Settings for a managed LanceDB (`db://`) connection.
#[derive(Clone, Debug)]
pub struct ManagedOptions {
    pub api_key: SecretString,
    pub region: String,
    /// Enterprise / private deployment URL replacing the region host.
    pub host_override: Option<String>,
    pub tls: ManagedTls,
    pub timeout: Option<Duration>,
}

/// A secret-free description of the identity a connection signs in as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePrincipal {
    /// How the credentials were chosen, e.g. "AWS profile `analytics`".
    pub source: String,
    /// A non-secret identifier when one is known locally (an access key id,
    /// storage account or service-account email). Never a secret value.
    pub identity: Option<String>,
}

impl fmt::Display for EffectivePrincipal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.identity {
            Some(identity) => write!(f, "{} ({identity})", self.source),
            None => f.write_str(&self.source),
        }
    }
}

/// Storage options for the SDK. `Debug` prints keys only.
#[derive(Clone, Default)]
pub(crate) struct StorageOptionMap(pub(crate) HashMap<String, String>);

impl fmt::Debug for StorageOptionMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut keys: Vec<&String> = self.0.keys().collect();
        keys.sort();
        f.debug_struct("StorageOptionMap")
            .field("keys", &keys)
            .finish()
    }
}

fn invalid(parameter: &'static str, reason: impl Into<String>) -> LanceError {
    LanceError::invalid_input(parameter, reason)
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Validate an endpoint URL: `https://` always, `http://` only with the
/// explicit plain-HTTP opt-in. No user info, query or fragment.
pub(crate) fn validate_endpoint(endpoint: &str, allow_http: bool) -> Result<String> {
    let endpoint = endpoint.trim().trim_end_matches('/');
    let (scheme, rest) = endpoint
        .split_once("://")
        .ok_or_else(|| invalid("endpoint", "expected an http:// or https:// URL"))?;
    match scheme.to_ascii_lowercase().as_str() {
        "https" => {}
        "http" if allow_http => {}
        "http" => {
            return Err(invalid(
                "endpoint",
                "plain http:// endpoints send data and signatures unencrypted; turn on the plain-HTTP option only for a local emulator",
            ));
        }
        _ => return Err(invalid("endpoint", "expected an http:// or https:// URL")),
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return Err(invalid("endpoint", "the endpoint needs a host name"));
    }
    if authority.contains('@')
        || rest.contains(['?', '#'])
        || endpoint.chars().any(char::is_whitespace)
    {
        return Err(invalid(
            "endpoint",
            "endpoints cannot carry credentials, query strings or spaces",
        ));
    }
    Ok(format!("{}://{rest}", scheme.to_ascii_lowercase()))
}

fn validate_region(region: &str) -> Result<()> {
    if region.len() > 64
        || !region
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(invalid(
            "region",
            "a region may contain only letters, digits, '-' and '_'",
        ));
    }
    Ok(())
}

impl ObjectStoreOptions {
    /// Build the SDK storage options for `location`, the redactor for every
    /// secret they contain, and the effective principal.
    pub(crate) fn build(
        &self,
        location: &RemoteLocation,
    ) -> Result<(StorageOptionMap, Redactor, EffectivePrincipal)> {
        let RemoteLocation::ObjectStore { provider, .. } = location else {
            return Err(invalid(
                "remote location",
                "object-store settings require an s3://, az://, abfss:// or gs:// location",
            ));
        };
        let provider = *provider;
        if let Some(expected) = self.credentials.provider()
            && expected != provider
        {
            return Err(invalid(
                "credentials",
                format!("these credentials are for {expected}, but the location is on {provider}"),
            ));
        }
        let mut options = HashMap::new();
        if let Some(timeout) = self.connect_timeout {
            options.insert(
                "connect_timeout".to_owned(),
                format!("{}s", timeout.as_secs().max(1)),
            );
        }
        let endpoint = non_empty(&self.endpoint)
            .map(|endpoint| validate_endpoint(endpoint, self.allow_http))
            .transpose()?;
        if let Some(endpoint) = &endpoint
            && endpoint.starts_with("http://")
        {
            // object_store refuses http:// unless asked; this never touches
            // certificate validation (`allow_invalid_certificates` is never set).
            options.insert("allow_http".to_owned(), "true".to_owned());
        }
        let region = non_empty(&self.region);
        if let Some(region) = region {
            validate_region(region)?;
        }

        let principal = match provider {
            ObjectStoreProvider::S3 => {
                if let Some(region) = region {
                    options.insert("aws_region".to_owned(), region.to_owned());
                }
                if let Some(endpoint) = &endpoint {
                    options.insert("aws_endpoint".to_owned(), endpoint.clone());
                }
                self.s3_credentials(&mut options)?
            }
            ObjectStoreProvider::Azure => {
                if region.is_some() {
                    return Err(invalid(
                        "region",
                        "Azure Blob Storage locations do not take a region; use the storage account",
                    ));
                }
                let account = non_empty(&self.azure_account);
                if let Some(account) = account {
                    if account.len() < 3
                        || account.len() > 24
                        || !account
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    {
                        return Err(invalid(
                            "azure account",
                            "a storage account name has 3-24 lowercase letters and digits",
                        ));
                    }
                    options.insert("azure_storage_account_name".to_owned(), account.to_owned());
                } else if !location.uri().starts_with("abfss://") {
                    return Err(invalid(
                        "azure account",
                        "az:// locations need the storage account name",
                    ));
                }
                if let Some(endpoint) = &endpoint {
                    options.insert("azure_storage_endpoint".to_owned(), endpoint.clone());
                }
                self.azure_credentials(&mut options, account)?
            }
            ObjectStoreProvider::Gcs => {
                if region.is_some() {
                    return Err(invalid(
                        "region",
                        "Google Cloud Storage locations do not take a region",
                    ));
                }
                if endpoint.is_some() {
                    return Err(invalid(
                        "endpoint",
                        "custom endpoints are only supported for S3-compatible and Azure storage",
                    ));
                }
                let (principal, contents) = self.gcs_credentials(&mut options)?;
                let redactor = Redactor::new(self.credentials.secrets(contents));
                return Ok((StorageOptionMap(options), redactor, principal));
            }
        };
        let redactor = Redactor::new(self.credentials.secrets(None));
        Ok((StorageOptionMap(options), redactor, principal))
    }

    fn s3_credentials(&self, options: &mut HashMap<String, String>) -> Result<EffectivePrincipal> {
        Ok(match &self.credentials {
            ObjectStoreCredentials::Ambient => EffectivePrincipal {
                source: "AWS default credential chain (environment, shared config, SSO, web identity or instance role)".to_owned(),
                identity: None,
            },
            ObjectStoreCredentials::AwsProfile { profile } => {
                let profile = profile.trim();
                if profile.is_empty()
                    || !profile
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@' | '+'))
                {
                    return Err(invalid("aws profile", "enter a profile name from your AWS config"));
                }
                options.insert("aws_profile".to_owned(), profile.to_owned());
                EffectivePrincipal {
                    source: format!("AWS profile `{profile}`"),
                    identity: None,
                }
            }
            ObjectStoreCredentials::AwsAccessKey {
                access_key_id,
                secret_access_key,
                session_token,
            } => {
                let access_key_id = access_key_id.trim();
                if !valid_access_key_id(access_key_id) {
                    return Err(invalid(
                        "access key id",
                        "enter the access key id: up to 128 characters, without spaces, slashes or commas",
                    ));
                }
                if secret_access_key.is_empty() {
                    return Err(invalid(
                        "secret access key",
                        "the secret access key is missing from the credential store; enter it again",
                    ));
                }
                options.insert("aws_access_key_id".to_owned(), access_key_id.to_owned());
                options.insert(
                    "aws_secret_access_key".to_owned(),
                    secret_access_key.expose().to_owned(),
                );
                if let Some(token) = session_token.as_ref().filter(|token| !token.is_empty()) {
                    options.insert("aws_session_token".to_owned(), token.expose().to_owned());
                }
                EffectivePrincipal {
                    source: "AWS access key".to_owned(),
                    identity: Some(mask_identifier(access_key_id)),
                }
            }
            _ => unreachable!("provider mismatch rejected above"),
        })
    }

    fn azure_credentials(
        &self,
        options: &mut HashMap<String, String>,
        account: Option<&str>,
    ) -> Result<EffectivePrincipal> {
        let identity = account.map(|account| format!("storage account {account}"));
        Ok(match &self.credentials {
            ObjectStoreCredentials::Ambient => EffectivePrincipal {
                source: "Azure default identity (environment, workload or managed identity)"
                    .to_owned(),
                identity,
            },
            ObjectStoreCredentials::AzureCli => {
                options.insert("azure_use_azure_cli".to_owned(), "true".to_owned());
                EffectivePrincipal {
                    source: "Azure CLI sign-in".to_owned(),
                    identity,
                }
            }
            ObjectStoreCredentials::AzureAccountKey { account_key } => {
                if account_key.is_empty() {
                    return Err(invalid(
                        "account key",
                        "the account key is missing from the credential store; enter it again",
                    ));
                }
                options.insert(
                    "azure_storage_account_key".to_owned(),
                    account_key.expose().to_owned(),
                );
                EffectivePrincipal {
                    source: "Azure storage account key".to_owned(),
                    identity,
                }
            }
            ObjectStoreCredentials::AzureSasToken { sas_token } => {
                if sas_token.is_empty() {
                    return Err(invalid(
                        "sas token",
                        "the SAS token is missing from the credential store; enter it again",
                    ));
                }
                options.insert(
                    "azure_storage_sas_token".to_owned(),
                    sas_token.expose().trim_start_matches('?').to_owned(),
                );
                EffectivePrincipal {
                    source: "Azure shared access signature".to_owned(),
                    identity,
                }
            }
            _ => unreachable!("provider mismatch rejected above"),
        })
    }

    fn gcs_credentials(
        &self,
        options: &mut HashMap<String, String>,
    ) -> Result<(EffectivePrincipal, Option<String>)> {
        Ok(match &self.credentials {
            ObjectStoreCredentials::Ambient => (
                EffectivePrincipal {
                    source: "Google Application Default Credentials".to_owned(),
                    identity: None,
                },
                None,
            ),
            ObjectStoreCredentials::GcsServiceAccountFile { path } => {
                let display = path.to_str().ok_or_else(|| {
                    invalid("service account file", "the path must be valid UTF-8")
                })?;
                if display.trim().is_empty() {
                    return Err(invalid("service account file", "choose the JSON key file"));
                }
                options.insert("google_service_account".to_owned(), display.to_owned());
                let contents = read_service_account_file(path);
                let identity = contents.as_deref().and_then(service_account_email);
                (
                    EffectivePrincipal {
                        source: "Google service-account key file".to_owned(),
                        identity,
                    },
                    contents,
                )
            }
            ObjectStoreCredentials::GcsServiceAccountKey { key_json } => {
                if key_json.is_empty() {
                    return Err(invalid(
                        "service account key",
                        "the service-account key is missing from the credential store; enter it again",
                    ));
                }
                let identity = service_account_email(key_json.expose());
                options.insert(
                    "google_service_account_key".to_owned(),
                    key_json.expose().to_owned(),
                );
                (
                    EffectivePrincipal {
                        source: "Google service-account key".to_owned(),
                        identity,
                    },
                    None,
                )
            }
            _ => unreachable!("provider mismatch rejected above"),
        })
    }
}

/// `AKIA…WXYZ`: enough to recognize the key, not enough to use it. Access
/// key ids are identifiers, but there is no reason to show all of one.
fn mask_identifier(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 8 {
        return "…".to_owned();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

#[derive(Deserialize)]
struct ServiceAccountKeyFields {
    client_email: Option<String>,
    private_key: Option<String>,
    private_key_id: Option<String>,
}

/// The `client_email` of a service-account key, the one non-secret field.
fn service_account_email(json: &str) -> Option<String> {
    serde_json::from_str::<ServiceAccountKeyFields>(json)
        .ok()?
        .client_email
        .filter(|email| email.contains('@') && email.len() <= 320)
}

fn read_service_account_file(path: &std::path::Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    // Service-account keys are a few KiB; refuse to slurp anything large.
    if !metadata.is_file() || metadata.len() > 64 * 1024 {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn collect_gcs_key_secrets(json: &str, out: &mut Vec<SecretString>) {
    let Ok(parsed) = serde_json::from_str::<ServiceAccountKeyFields>(json) else {
        return;
    };
    if let Some(private_key) = parsed.private_key.filter(|value| !value.trim().is_empty()) {
        if let Ok(escaped) = serde_json::to_string(&private_key)
            && let Some(inner) = escaped.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
            && inner != private_key
        {
            out.push(SecretString::new(inner));
        }
        out.push(SecretString::new(private_key));
    }
    if let Some(private_key_id) = parsed
        .private_key_id
        .filter(|value| !value.trim().is_empty())
    {
        out.push(SecretString::new(private_key_id));
    }
}

fn expand_percent_encoded_secrets(secrets: &mut Vec<SecretString>) {
    let mut extras = Vec::new();
    for secret in secrets.iter() {
        let value = secret.expose();
        if !value.contains(['/', '+', '=', '&']) {
            continue;
        }
        let upper = percent_encode_secret(value, true);
        let lower = percent_encode_secret(value, false);
        if lower != upper {
            extras.push(SecretString::new(lower));
        }
        extras.push(SecretString::new(upper));
    }
    secrets.extend(extras);
}

fn percent_encode_secret(value: &str, uppercase: bool) -> String {
    let mut out = String::with_capacity(value.len() + 16);
    for ch in value.chars() {
        match ch {
            '/' => out.push_str(if uppercase { "%2F" } else { "%2f" }),
            '+' => out.push_str(if uppercase { "%2B" } else { "%2b" }),
            '=' => out.push_str(if uppercase { "%3D" } else { "%3d" }),
            '&' => out.push_str("%26"),
            other => out.push(other),
        }
    }
    out
}

/// Whether a plain `http://` host override is acceptable. Saved profiles and
/// the connection dialog always use [`ManagedHostPolicy::HttpsOnly`]; the
/// loopback allowance exists only so tests can drive the managed client
/// against a local open-source LanceDB REST server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ManagedHostPolicy {
    HttpsOnly,
    #[cfg_attr(not(any(test, feature = "loopback-http-tests")), allow(dead_code))]
    AllowLoopbackHttp,
}

/// True when a validated endpoint's host is `localhost`, `127.0.0.1` or `[::1]`.
fn is_loopback_endpoint(endpoint: &str) -> bool {
    let Some((_, rest)) = endpoint.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

/// An S3 access key id as S3-compatible stores issue them. AWS keys are
/// letters and digits, but MinIO, RustFS, Ceph and others accept hyphens,
/// underscores and dots too, so only what breaks a SigV4 request is refused:
/// whitespace and control characters, `/` (the credential scope separator)
/// and `,` (the Authorization header's parameter separator).
fn valid_access_key_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '/' | ','))
}

impl ManagedOptions {
    #[cfg(test)]
    pub(crate) fn validate(&self) -> Result<(Option<String>, Redactor, EffectivePrincipal)> {
        self.validate_with(ManagedHostPolicy::HttpsOnly)
    }

    pub(crate) fn validate_with(
        &self,
        policy: ManagedHostPolicy,
    ) -> Result<(Option<String>, Redactor, EffectivePrincipal)> {
        if self.api_key.is_empty() {
            return Err(invalid(
                "api key",
                "the LanceDB API key is missing from the credential store; enter it again",
            ));
        }
        let region = self.region.trim();
        if region.is_empty() {
            return Err(invalid(
                "region",
                "managed LanceDB connections need a region",
            ));
        }
        validate_region(region)?;
        let host_override = self
            .host_override
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(|host| {
                let loopback_http = policy == ManagedHostPolicy::AllowLoopbackHttp
                    && host.to_ascii_lowercase().starts_with("http://")
                    && is_loopback_endpoint(host);
                validate_endpoint(host, loopback_http)
            })
            .transpose()?;
        for (parameter, path) in [
            ("tls ca file", &self.tls.ca_file),
            ("tls client certificate", &self.tls.client_cert_file),
            ("tls client key", &self.tls.client_key_file),
        ] {
            if let Some(path) = path
                && path.to_str().is_none()
            {
                return Err(invalid(parameter, "the path must be valid UTF-8"));
            }
        }
        if self.tls.client_cert_file.is_some() != self.tls.client_key_file.is_some() {
            return Err(invalid(
                "tls client certificate",
                "a client certificate needs its private key file, and the other way round",
            ));
        }
        let mut managed_secrets = vec![self.api_key.clone()];
        expand_percent_encoded_secrets(&mut managed_secrets);
        Ok((
            host_override,
            Redactor::new(managed_secrets),
            EffectivePrincipal {
                source: "LanceDB API key".to_owned(),
                identity: None,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::parse_remote_uri;

    fn s3() -> RemoteLocation {
        parse_remote_uri("s3://bucket/db").unwrap()
    }

    #[test]
    fn s3_static_keys_map_to_storage_options_and_stay_out_of_debug() {
        let options = ObjectStoreOptions {
            region: Some("us-west-2".into()),
            endpoint: Some("https://minio.example.com:9000/".into()),
            credentials: ObjectStoreCredentials::AwsAccessKey {
                access_key_id: concat!("AKIA", "IOSFODNN7EXAMPLE").into(),
                secret_access_key: concat!("wJalrXUtnFEMI", "/K7MDENG/bPxRfiCY").into(),
                session_token: Some("FwoGZXIvYXdzEJr".into()),
            },
            connect_timeout: Some(Duration::from_secs(15)),
            ..Default::default()
        };
        let (map, redactor, principal) = options.build(&s3()).unwrap();
        assert_eq!(map.0["aws_region"], "us-west-2");
        assert_eq!(map.0["aws_endpoint"], "https://minio.example.com:9000");
        assert_eq!(
            map.0["aws_secret_access_key"],
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCY"
        );
        assert_eq!(map.0["aws_session_token"], "FwoGZXIvYXdzEJr");
        assert_eq!(map.0["connect_timeout"], "15s");
        assert!(!map.0.contains_key("allow_http"));
        assert!(!map.0.contains_key("allow_invalid_certificates"));
        assert_eq!(principal.identity.as_deref(), Some("AKIA…MPLE"));
        for text in [
            format!("{map:?}"),
            format!("{options:?}"),
            format!("{principal}"),
            redactor.redact("bad secret wJalrXUtnFEMI/K7MDENG/bPxRfiCY token FwoGZXIvYXdzEJr"),
        ] {
            assert!(!text.contains("wJalrXUtnFEMI"), "{text}");
            assert!(!text.contains("FwoGZXIvYXdzEJr"), "{text}");
        }
    }

    #[test]
    fn s3_compatible_access_key_ids_with_hyphens_are_accepted() {
        for id in [
            "sqlly-demo",
            "minio_admin.key-01",
            concat!("AKIA", "IOSFODNN7EXAMPLE"),
        ] {
            assert!(valid_access_key_id(id), "{id}");
            let options = ObjectStoreOptions {
                region: Some("us-east-1".into()),
                credentials: ObjectStoreCredentials::AwsAccessKey {
                    access_key_id: id.into(),
                    secret_access_key: "secret".into(),
                    session_token: None,
                },
                ..Default::default()
            };
            let (map, _, _) = options.build(&s3()).unwrap();
            assert_eq!(map.0["aws_access_key_id"], id);
        }
        for id in ["", "has space", "a/b", "a,b", "tab\there", &"x".repeat(129)] {
            assert!(!valid_access_key_id(id), "{id:?}");
        }
    }

    #[test]
    fn plain_http_needs_the_explicit_opt_in_and_never_disables_tls_checks() {
        let mut options = ObjectStoreOptions {
            endpoint: Some("http://127.0.0.1:9000".into()),
            region: Some("us-east-1".into()),
            ..Default::default()
        };
        assert!(options.build(&s3()).is_err());
        options.allow_http = true;
        let (map, _, _) = options.build(&s3()).unwrap();
        assert_eq!(map.0["allow_http"], "true");
        assert!(!map.0.contains_key("allow_invalid_certificates"));
        // The opt-in alone does nothing for https endpoints.
        options.endpoint = Some("https://s3.example.com".into());
        let (map, _, _) = options.build(&s3()).unwrap();
        assert!(!map.0.contains_key("allow_http"));
    }

    #[test]
    fn profiles_ambient_and_provider_mismatches() {
        let options = ObjectStoreOptions {
            credentials: ObjectStoreCredentials::AwsProfile {
                profile: "analytics".into(),
            },
            ..Default::default()
        };
        let (map, _, principal) = options.build(&s3()).unwrap();
        assert_eq!(map.0["aws_profile"], "analytics");
        assert_eq!(principal.to_string(), "AWS profile `analytics`");
        let gcs = parse_remote_uri("gs://bucket/db").unwrap();
        let error = options.build(&gcs).unwrap_err().to_string();
        assert!(error.contains("Google Cloud Storage"), "{error}");
        let ambient = ObjectStoreOptions::default();
        let (map, _, principal) = ambient.build(&gcs).unwrap();
        assert!(map.0.is_empty());
        assert!(principal.source.contains("Application Default"));
    }

    #[test]
    fn azure_requires_an_account_and_maps_sas_and_keys() {
        let az = parse_remote_uri("az://container/db").unwrap();
        let mut options = ObjectStoreOptions {
            credentials: ObjectStoreCredentials::AzureSasToken {
                sas_token: "?sv=2022&sig=abc123secret".into(),
            },
            ..Default::default()
        };
        assert!(options.build(&az).is_err());
        options.azure_account = Some("myaccount".into());
        let (map, redactor, principal) = options.build(&az).unwrap();
        assert_eq!(map.0["azure_storage_account_name"], "myaccount");
        assert_eq!(map.0["azure_storage_sas_token"], "sv=2022&sig=abc123secret");
        assert_eq!(
            principal.identity.as_deref(),
            Some("storage account myaccount")
        );
        assert!(
            !redactor
                .redact("sv=2022&sig=abc123secret")
                .contains("abc123secret")
        );
        options.azure_account = Some("Bad_Account".into());
        assert!(options.build(&az).is_err());
        let abfss = parse_remote_uri("abfss://c1c@acct.dfs.core.windows.net/x").unwrap();
        options.azure_account = None;
        options.credentials = ObjectStoreCredentials::AzureCli;
        let (map, _, _) = options.build(&abfss).unwrap();
        assert_eq!(map.0["azure_use_azure_cli"], "true");
    }

    #[test]
    fn gcs_service_account_keys_show_only_the_email() {
        let gcs = parse_remote_uri("gs://bucket/db").unwrap();
        let key = r#"{"type":"service_account","client_email":"reader@proj.iam.gserviceaccount.com","private_key":"-----BEGIN PRIVATE KEY-----\nMIIEsecret\n-----END PRIVATE KEY-----\n"}"#;
        let options = ObjectStoreOptions {
            credentials: ObjectStoreCredentials::GcsServiceAccountKey {
                key_json: key.into(),
            },
            ..Default::default()
        };
        let (map, redactor, principal) = options.build(&gcs).unwrap();
        assert_eq!(map.0["google_service_account_key"], key);
        assert_eq!(
            principal.identity.as_deref(),
            Some("reader@proj.iam.gserviceaccount.com")
        );
        assert!(
            !redactor
                .redact(&format!("parse failed: {key}"))
                .contains("MIIEsecret")
        );
        let bad = ObjectStoreOptions {
            endpoint: Some("https://storage.example".into()),
            ..Default::default()
        };
        assert!(bad.build(&gcs).is_err());
    }

    #[test]
    fn endpoints_reject_credentials_queries_and_odd_schemes() {
        for endpoint in [
            "https://user:pw@minio.local",
            "https://minio.local/?token=1",
            "ftp://minio.local",
            "minio.local",
            "https://",
        ] {
            assert!(validate_endpoint(endpoint, true).is_err(), "{endpoint}");
        }
        assert_eq!(
            validate_endpoint("HTTPS://Host.example/", false).unwrap(),
            "https://Host.example"
        );
    }

    #[test]
    fn managed_options_require_key_region_and_paired_client_certs() {
        let mut managed = ManagedOptions {
            api_key: "sk_lancedb_secret".into(),
            region: "us-east-1".into(),
            host_override: Some("https://lancedb.internal.example".into()),
            tls: ManagedTls::default(),
            timeout: None,
        };
        let (host, redactor, principal) = managed.validate().unwrap();
        assert_eq!(host.as_deref(), Some("https://lancedb.internal.example"));
        assert_eq!(principal.source, "LanceDB API key");
        assert!(
            !redactor
                .redact("key sk_lancedb_secret")
                .contains("sk_lancedb_secret")
        );
        assert!(!format!("{managed:?}").contains("sk_lancedb_secret"));
        managed.tls.client_cert_file = Some("/tmp/client.pem".into());
        assert!(managed.validate().is_err());
        managed.tls.client_cert_file = None;
        managed.host_override = Some("http://lancedb.internal.example".into());
        assert!(managed.validate().is_err(), "managed hosts must use https");
        managed.host_override = Some("http://127.0.0.1:8080".into());
        assert!(
            managed.validate().is_err(),
            "saved profiles may not use plain http, even on loopback"
        );
        let (host, ..) = managed
            .validate_with(ManagedHostPolicy::AllowLoopbackHttp)
            .unwrap();
        assert_eq!(host.as_deref(), Some("http://127.0.0.1:8080"));
        for host in ["http://[::1]:9000", "http://LOCALHOST:1"] {
            managed.host_override = Some(host.into());
            assert!(
                managed
                    .validate_with(ManagedHostPolicy::AllowLoopbackHttp)
                    .is_ok(),
                "{host}"
            );
        }
        for host in [
            "http://lancedb.internal.example",
            "http://127.0.0.1.example.com",
            "http://localhost.evil.example:80",
            "http://10.0.0.5:8080",
        ] {
            managed.host_override = Some(host.into());
            assert!(
                managed
                    .validate_with(ManagedHostPolicy::AllowLoopbackHttp)
                    .is_err(),
                "the test allowance covers loopback only: {host}"
            );
        }
        managed.host_override = None;
        managed.region = " ".into();
        assert!(managed.validate().is_err());
        managed.region = "us-east-1".into();
        managed.api_key = "".into();
        assert!(managed.validate().is_err());
    }

    #[test]
    fn redacts_trimmed_sas_gcs_key_file_and_percent_encoded_secrets() {
        // 1. Trimmed SAS token (without leading `?`) and percent-encoded variants.
        let az = parse_remote_uri("az://container/db").unwrap();
        let az_options = ObjectStoreOptions {
            azure_account: Some("myaccount".into()),
            credentials: ObjectStoreCredentials::AzureSasToken {
                sas_token: "?sv=2022&sp=rl&sig=abc+def/ghi==".into(),
            },
            ..Default::default()
        };
        let (_, az_redactor, _) = az_options.build(&az).unwrap();
        for leaked in [
            "sv=2022&sp=rl&sig=abc+def/ghi==",
            "sv%3D2022%26sp%3Drl%26sig%3Dabc%2Bdef%2Fghi%3D%3D",
            "sv%3d2022%26sp%3drl%26sig%3dabc%2bdef%2fghi%3d%3d",
        ] {
            let output = az_redactor.redact(&format!("failed with {leaked} in body"));
            assert!(!output.contains("abc"), "leaked `{leaked}` -> `{output}`");
        }

        // 2. Percent-encoded AWS secret access key.
        let s3_options = ObjectStoreOptions {
            region: Some("us-east-1".into()),
            credentials: ObjectStoreCredentials::AwsAccessKey {
                access_key_id: concat!("AKIA", "IOSFODNN7EXAMPLE").into(),
                secret_access_key: concat!("wJalrXUtnFEMI", "/K7MDENG+bPxRfiCY=").into(),
                session_token: None,
            },
            ..Default::default()
        };
        let (_, s3_redactor, _) = s3_options.build(&s3()).unwrap();
        for leaked in [
            "wJalrXUtnFEMI%2FK7MDENG%2BbPxRfiCY%3D",
            "wJalrXUtnFEMI%2fK7MDENG%2bbPxRfiCY%3d",
        ] {
            let output = s3_redactor.redact(&format!("query {leaked} failed"));
            assert!(
                !output.contains("wJalrXUtnFEMI"),
                "leaked `{leaked}` -> `{output}`"
            );
        }

        // 3. GCS service-account key file: raw private_key, JSON-escaped private_key, private_key_id.
        let gcs = parse_remote_uri("gs://bucket/db").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let key_path = dir.path().join("sa.json");
        let key_json = concat!(
            r#"{"type":"service_account","client_email":"sa@proj.iam.gserviceaccount.com","private_key_id":"keyid_9876543210","private_key":"-----BEGIN PRIVATE"#,
            r#" KEY-----\nMIIEfileSecretBody\n-----END PRIVATE KEY-----\n"}"#
        );
        std::fs::write(&key_path, key_json).unwrap();
        let gcs_options = ObjectStoreOptions {
            credentials: ObjectStoreCredentials::GcsServiceAccountFile { path: key_path },
            ..Default::default()
        };
        let (_, gcs_redactor, principal) = gcs_options.build(&gcs).unwrap();
        assert_eq!(
            principal.identity.as_deref(),
            Some("sa@proj.iam.gserviceaccount.com")
        );
        for message in [
            "bad key id keyid_9876543210",
            concat!(
                "raw key:\n-----BEGIN PRIVATE",
                " KEY-----\nMIIEfileSecretBody\n-----END PRIVATE KEY-----\n"
            ),
            concat!(
                r#"escaped: -----BEGIN PRIVATE"#,
                r#" KEY-----\nMIIEfileSecretBody\n-----END PRIVATE KEY-----\n"#
            ),
        ] {
            let output = gcs_redactor.redact(message);
            assert!(!output.contains("keyid_9876543210"), "{output}");
            assert!(!output.contains("MIIEfileSecretBody"), "{output}");
        }
    }
}

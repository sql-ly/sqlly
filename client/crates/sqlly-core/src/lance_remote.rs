//! Secret-free profile model for Lance / LanceDB connections that live in an
//! object store (`s3://`, `az://`/`abfss://`, `gs://`) or a managed LanceDB
//! deployment (`db://`).
//!
//! The location itself is the profile's `server`; this module holds the
//! sign-in choice and the provider settings. Secret values never appear
//! here: keys, SAS tokens, service-account JSON and API keys are
//! [`SecretRef`]s into the OS credential store (`InMemory` references exist
//! only on runtime clones, exactly like SQL-login passwords). Duplicating or
//! exporting a profile drops every secret reference so the copy never shares
//! or silently re-uses another profile's credentials.
//!
//! Pure: no file system, keyring or network access.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sqlly_lang::sqlmodel::DatabaseType;

use crate::connection::SecretRef;

/// Where a remote Lance location lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LanceRemoteProvider {
    /// Amazon S3 or an S3-compatible service.
    S3,
    Azure,
    Gcs,
    /// Managed LanceDB (Cloud / Enterprise). Preview.
    Managed,
}

impl LanceRemoteProvider {
    pub fn is_managed(self) -> bool {
        self == Self::Managed
    }
}

/// How a remote Lance connection signs in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum LanceRemoteCredentials {
    /// The provider's default identity chain (AWS environment/config/SSO/
    /// instance role, Azure environment/managed identity, Google ADC).
    /// SQLLY stores nothing.
    #[default]
    Ambient,
    /// A named profile from the AWS shared config files.
    #[serde(rename_all = "camelCase")]
    AwsProfile { profile: String },
    /// A static access key id plus a keyring reference to its secret.
    #[serde(rename_all = "camelCase")]
    AwsAccessKey {
        access_key_id: String,
        secret_ref: SecretRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token_ref: Option<SecretRef>,
    },
    /// The signed-in Azure CLI account.
    AzureCli,
    #[serde(rename_all = "camelCase")]
    AzureAccountKey { secret_ref: SecretRef },
    #[serde(rename_all = "camelCase")]
    AzureSasToken { secret_ref: SecretRef },
    /// A Google service-account JSON key file (the path is not a secret).
    #[serde(rename_all = "camelCase")]
    GcsServiceAccountFile { path: PathBuf },
    /// A Google service-account JSON key held in the credential store.
    #[serde(rename_all = "camelCase")]
    GcsServiceAccountKey { secret_ref: SecretRef },
    /// A managed LanceDB API key.
    #[serde(rename_all = "camelCase")]
    ApiKey { secret_ref: SecretRef },
}

impl LanceRemoteCredentials {
    /// The provider these credentials can sign in to; `None` for ambient.
    pub fn provider(&self) -> Option<LanceRemoteProvider> {
        match self {
            Self::Ambient => None,
            Self::AwsProfile { .. } | Self::AwsAccessKey { .. } => Some(LanceRemoteProvider::S3),
            Self::AzureCli | Self::AzureAccountKey { .. } | Self::AzureSasToken { .. } => {
                Some(LanceRemoteProvider::Azure)
            }
            Self::GcsServiceAccountFile { .. } | Self::GcsServiceAccountKey { .. } => {
                Some(LanceRemoteProvider::Gcs)
            }
            Self::ApiKey { .. } => Some(LanceRemoteProvider::Managed),
        }
    }

    /// Every secret reference these credentials hold.
    pub fn secret_refs(&self) -> Vec<&SecretRef> {
        match self {
            Self::AwsAccessKey {
                secret_ref,
                session_token_ref,
                ..
            } => std::iter::once(secret_ref)
                .chain(session_token_ref.as_ref())
                .collect(),
            Self::AzureAccountKey { secret_ref }
            | Self::AzureSasToken { secret_ref }
            | Self::GcsServiceAccountKey { secret_ref }
            | Self::ApiKey { secret_ref } => vec![secret_ref],
            Self::Ambient
            | Self::AwsProfile { .. }
            | Self::AzureCli
            | Self::GcsServiceAccountFile { .. } => Vec::new(),
        }
    }

    /// The same sign-in choice with every secret reference emptied, so a
    /// duplicate or an imported profile asks for its secrets again.
    pub fn without_secrets(&self) -> Self {
        let empty = SecretRef::empty_in_memory;
        match self {
            Self::AwsAccessKey {
                access_key_id,
                session_token_ref,
                ..
            } => Self::AwsAccessKey {
                access_key_id: access_key_id.clone(),
                secret_ref: empty(),
                session_token_ref: session_token_ref.as_ref().map(|_| empty()),
            },
            Self::AzureAccountKey { .. } => Self::AzureAccountKey {
                secret_ref: empty(),
            },
            Self::AzureSasToken { .. } => Self::AzureSasToken {
                secret_ref: empty(),
            },
            Self::GcsServiceAccountKey { .. } => Self::GcsServiceAccountKey {
                secret_ref: empty(),
            },
            Self::ApiKey { .. } => Self::ApiKey {
                secret_ref: empty(),
            },
            other => other.clone(),
        }
    }

    /// Whether a required secret reference is empty (must be re-entered).
    pub fn needs_secret(&self) -> bool {
        match self {
            Self::AwsAccessKey { secret_ref, .. }
            | Self::AzureAccountKey { secret_ref }
            | Self::AzureSasToken { secret_ref }
            | Self::GcsServiceAccountKey { secret_ref }
            | Self::ApiKey { secret_ref } => secret_ref.is_empty_in_memory(),
            _ => false,
        }
    }
}

/// Provider settings for a remote Lance profile. Secret-free.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LanceRemoteConfig {
    pub provider: LanceRemoteProvider,
    /// AWS region (S3 / S3-compatible) or managed LanceDB region.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// S3-compatible or Azure endpoint URL, or the managed Enterprise host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// Allow a plain `http://` endpoint (local emulators only). Never
    /// disables certificate verification.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_http: bool,
    /// Azure storage account name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub azure_account: Option<String>,
    #[serde(default)]
    pub credentials: LanceRemoteCredentials,
}

impl LanceRemoteConfig {
    /// Default settings (ambient sign-in, or an empty API key for managed)
    /// for a normalized location.
    pub fn for_provider(provider: LanceRemoteProvider) -> Self {
        Self {
            provider,
            region: None,
            endpoint: None,
            allow_http: false,
            azure_account: None,
            credentials: if provider.is_managed() {
                LanceRemoteCredentials::ApiKey {
                    secret_ref: SecretRef::empty_in_memory(),
                }
            } else {
                LanceRemoteCredentials::Ambient
            },
        }
    }

    /// A copy safe to duplicate, export or import: no secret references.
    pub fn without_secrets(&self) -> Self {
        Self {
            credentials: self.credentials.without_secrets(),
            ..self.clone()
        }
    }

    /// Structural problems with this config for `location` (already
    /// normalized) and `engine`. Connect-time validation in the adapter
    /// repeats the provider-specific checks.
    pub fn validate(&self, location: &str, engine: DatabaseType) -> Vec<String> {
        let mut errors = Vec::new();
        match normalize_lance_remote_uri(location) {
            Ok((provider, normalized)) => {
                if provider != self.provider {
                    errors.push("The cloud location does not match the selected provider".into());
                }
                if normalized != location {
                    errors.push("The cloud location is not normalized".into());
                }
                if provider.is_managed() && engine != DatabaseType::LanceDb {
                    errors.push("Managed LanceDB locations need the LanceDB engine".into());
                }
                if engine == DatabaseType::Lance && !is_raw_dataset_uri(&normalized) {
                    errors.push("A raw Lance profile must name one .lance dataset".into());
                }
            }
            Err(error) => errors.push(error),
        }
        if let Some(expected) = self.credentials.provider()
            && expected != self.provider
        {
            errors.push("The sign-in method does not match the cloud provider".into());
        }
        if self.provider.is_managed() {
            if !matches!(self.credentials, LanceRemoteCredentials::ApiKey { .. }) {
                errors.push("Managed LanceDB connections sign in with an API key".into());
            }
            if self
                .region
                .as_deref()
                .is_none_or(|region| region.trim().is_empty())
            {
                errors.push("Managed LanceDB connections need a region".into());
            }
            if location == "db://" && self.endpoint.is_none() {
                errors.push("db:// without a database name needs an Enterprise host".into());
            }
            if self.allow_http {
                errors.push("Managed LanceDB connections require HTTPS".into());
            }
        }
        if self.provider == LanceRemoteProvider::Azure
            && self.azure_account.is_none()
            && !location.starts_with("abfss://")
        {
            errors.push("Azure locations need the storage account name".into());
        }
        if self.allow_http
            && !self
                .endpoint
                .as_deref()
                .is_some_and(|endpoint| endpoint.trim().to_ascii_lowercase().starts_with("http://"))
        {
            errors.push("Plain HTTP is only allowed together with an http:// endpoint".into());
        }
        errors
    }
}

/// Whether `input` names an object-store or managed LanceDB location.
pub fn is_lance_remote_uri(input: &str) -> bool {
    input
        .trim()
        .split_once("://")
        .is_some_and(|(scheme, _)| scheme_provider(&scheme.to_ascii_lowercase()).is_some())
}

fn scheme_provider(scheme: &str) -> Option<Result<(LanceRemoteProvider, &'static str), String>> {
    Some(match scheme {
        "s3" => Ok((LanceRemoteProvider::S3, "s3")),
        "az" | "azure" => Ok((LanceRemoteProvider::Azure, "az")),
        "abfss" => Ok((LanceRemoteProvider::Azure, "abfss")),
        "gs" | "gcs" => Ok((LanceRemoteProvider::Gcs, "gs")),
        "db" => Ok((LanceRemoteProvider::Managed, "db")),
        "s3a" | "s3n" => Err("Use s3:// instead of Hadoop-style s3a:// or s3n:// locations".into()),
        "s3+ddb" => Err("s3+ddb:// is a write-only commit store; use s3:// to read".into()),
        "abfs" | "wasb" | "wasbs" | "adl" => Err(
            "Use az://container/path or abfss://container@account.dfs.core.windows.net/path".into(),
        ),
        _ => return None,
    })
}

/// Normalize a cloud Lance location: lowercase scheme, aliases (`gcs://` →
/// `gs://`, `azure://` → `az://`), collapsed and trimmed slashes. Rejects
/// anything that could carry a secret (user info, query, fragment) without
/// echoing it. The adapter applies the provider's full naming rules when it
/// connects.
pub fn normalize_lance_remote_uri(input: &str) -> Result<(LanceRemoteProvider, String), String> {
    let input = input.trim();
    if input.chars().any(char::is_control) {
        return Err("The cloud location contains control characters".into());
    }
    let (scheme, rest) = input
        .split_once("://")
        .ok_or_else(|| "Expected s3://, az://, abfss://, gs:// or db://".to_string())?;
    let (provider, canonical) = scheme_provider(&scheme.to_ascii_lowercase())
        .ok_or_else(|| "Expected s3://, az://, abfss://, gs:// or db://".to_string())??;
    if rest.contains('?') || rest.contains('#') {
        return Err(
            "Cloud locations cannot contain query strings or fragments; enter credentials in the sign-in settings"
                .into(),
        );
    }
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    let user_info_allowed = canonical == "abfss";
    if authority.contains(':') || (!user_info_allowed && authority.contains('@')) {
        return Err(
            "Cloud locations cannot embed credentials or ports; use the sign-in and endpoint settings"
                .into(),
        );
    }
    if provider.is_managed() {
        if !path.trim_matches('/').is_empty() {
            return Err("A managed LanceDB location names one database: db://database".into());
        }
        return Ok((provider, format!("db://{authority}")));
    }
    if authority.is_empty() {
        return Err("The cloud location needs a bucket or container name".into());
    }
    if user_info_allowed && authority.matches('@').count() != 1 {
        return Err(
            "abfss:// locations look like abfss://container@account.dfs.core.windows.net/path"
                .into(),
        );
    }
    let authority = match authority.split_once('@') {
        Some((container, host)) => format!("{container}@{}", host.to_ascii_lowercase()),
        None => authority.to_string(),
    };
    let mut uri = format!("{canonical}://{authority}");
    for segment in path.split('/').filter(|segment| !segment.is_empty()) {
        if segment == "." || segment == ".." {
            return Err("`.` and `..` are not allowed in cloud locations".into());
        }
        uri.push('/');
        uri.push_str(segment);
    }
    Ok((provider, uri))
}

/// Whether a normalized location's last segment is a `.lance` dataset.
pub fn is_raw_dataset_uri(uri: &str) -> bool {
    uri.rsplit('/').next().is_some_and(|segment| {
        segment.len() > ".lance".len() && segment.to_ascii_lowercase().ends_with(".lance")
    }) && uri.trim_end_matches('/').matches('/').count() >= 3
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::SecretProvider;

    fn keychain(key: &str) -> SecretRef {
        SecretRef {
            provider: SecretProvider::MacOsKeychain,
            key: key.into(),
        }
    }

    #[test]
    fn normalizes_and_rejects_without_echoing_secrets() {
        assert_eq!(
            normalize_lance_remote_uri(" S3://bucket//a//t.lance/ ").unwrap(),
            (LanceRemoteProvider::S3, "s3://bucket/a/t.lance".into())
        );
        assert_eq!(
            normalize_lance_remote_uri("gcs://b/db").unwrap().1,
            "gs://b/db"
        );
        assert_eq!(
            normalize_lance_remote_uri("Azure://c/db").unwrap().1,
            "az://c/db"
        );
        assert_eq!(
            normalize_lance_remote_uri("abfss://c@ACCT.dfs.core.windows.net/x")
                .unwrap()
                .1,
            "abfss://c@acct.dfs.core.windows.net/x"
        );
        assert_eq!(
            normalize_lance_remote_uri("db://prod").unwrap(),
            (LanceRemoteProvider::Managed, "db://prod".into())
        );
        for input in [
            "s3://AKIA:hunter2secret@bucket/t.lance",
            "s3://bucket/t.lance?X-Amz-Signature=hunter2secret",
            "db://key:hunter2secret@prod",
            "s3a://bucket/x",
            "s3://",
            "ftp://x/y",
            "db://prod/table",
            "s3://bucket/../x",
        ] {
            let error = normalize_lance_remote_uri(input).unwrap_err();
            assert!(!error.contains("hunter2secret"), "{error}");
        }
        assert!(is_lance_remote_uri("GS://b/x"));
        assert!(!is_lance_remote_uri("/tmp/t.lance"));
        assert!(is_raw_dataset_uri("s3://b/t.lance"));
        assert!(!is_raw_dataset_uri("s3://t.lance"));
        assert!(!is_raw_dataset_uri("s3://b/db"));
    }

    #[test]
    fn keyring_references_round_trip_and_hold_no_values() {
        let keyed = LanceRemoteConfig {
            credentials: LanceRemoteCredentials::ApiKey {
                secret_ref: keychain("a1b2"),
            },
            region: Some("us-east-1".into()),
            ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
        };
        let json = serde_json::to_string(&keyed).unwrap();
        assert!(
            json.contains("\"key\":\"a1b2\""),
            "keyring references persist: {json}"
        );
        assert_eq!(
            serde_json::from_str::<LanceRemoteConfig>(&json).unwrap(),
            keyed
        );
    }

    #[test]
    fn without_secrets_empties_every_reference() {
        for credentials in [
            LanceRemoteCredentials::AwsAccessKey {
                access_key_id: "AKIAEXAMPLE".into(),
                secret_ref: keychain("1"),
                session_token_ref: Some(keychain("2")),
            },
            LanceRemoteCredentials::AzureAccountKey {
                secret_ref: keychain("3"),
            },
            LanceRemoteCredentials::AzureSasToken {
                secret_ref: keychain("4"),
            },
            LanceRemoteCredentials::GcsServiceAccountKey {
                secret_ref: keychain("5"),
            },
            LanceRemoteCredentials::ApiKey {
                secret_ref: keychain("6"),
            },
        ] {
            assert!(!credentials.secret_refs().is_empty());
            let stripped = credentials.without_secrets();
            assert!(
                stripped
                    .secret_refs()
                    .iter()
                    .all(|r| r.is_empty_in_memory())
            );
            assert!(stripped.needs_secret());
            assert_eq!(stripped.provider(), credentials.provider());
        }
        let profile = LanceRemoteCredentials::AwsProfile {
            profile: "dev".into(),
        };
        assert_eq!(profile.without_secrets(), profile);
        assert!(!profile.needs_secret());
    }

    #[test]
    fn validation_catches_mismatches() {
        let s3 = LanceRemoteConfig::for_provider(LanceRemoteProvider::S3);
        assert!(
            s3.validate("s3://b/t.lance", DatabaseType::Lance)
                .is_empty()
        );
        assert!(s3.validate("s3://b/db", DatabaseType::LanceDb).is_empty());
        assert!(!s3.validate("s3://b/db", DatabaseType::Lance).is_empty());
        assert!(!s3.validate("gs://b/db", DatabaseType::LanceDb).is_empty());
        assert!(!s3.validate("S3://b/db", DatabaseType::LanceDb).is_empty());
        let mut azure = LanceRemoteConfig::for_provider(LanceRemoteProvider::Azure);
        assert!(
            !azure
                .validate("az://c/db", DatabaseType::LanceDb)
                .is_empty()
        );
        azure.azure_account = Some("acct".into());
        assert!(
            azure
                .validate("az://c/db", DatabaseType::LanceDb)
                .is_empty()
        );
        azure.credentials = LanceRemoteCredentials::AwsProfile {
            profile: "x".into(),
        };
        assert!(
            !azure
                .validate("az://c/db", DatabaseType::LanceDb)
                .is_empty()
        );
        let mut managed = LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed);
        assert!(
            !managed
                .validate("db://prod", DatabaseType::LanceDb)
                .is_empty()
        );
        managed.region = Some("us-east-1".into());
        assert!(
            managed
                .validate("db://prod", DatabaseType::LanceDb)
                .is_empty()
        );
        assert!(
            !managed
                .validate("db://prod", DatabaseType::Lance)
                .is_empty()
        );
        assert!(!managed.validate("db://", DatabaseType::LanceDb).is_empty());
        managed.allow_http = true;
        managed.endpoint = Some("http://127.0.0.1:8080".into());
        assert!(
            managed
                .validate("db://prod", DatabaseType::LanceDb)
                .iter()
                .any(|error| error.contains("HTTPS")),
            "managed connections must reject allow_http"
        );
        let mut http = LanceRemoteConfig::for_provider(LanceRemoteProvider::S3);
        http.allow_http = true;
        assert!(!http.validate("s3://b/db", DatabaseType::LanceDb).is_empty());
        http.endpoint = Some("http://127.0.0.1:9000".into());
        assert!(http.validate("s3://b/db", DatabaseType::LanceDb).is_empty());
    }
}

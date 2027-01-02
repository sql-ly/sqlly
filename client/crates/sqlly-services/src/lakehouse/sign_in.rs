//! Credentials for object storage: chosen per source, kept in the OS
//! credential store or taken from a sign-in that already exists on this
//! machine, and given to DuckDB as temporary secrets.

use std::time::SystemTime;

use aws_credential_types::Credentials;
use serde::{Deserialize, Serialize};
use sqlly_core::DisplayMessage;
use sqlly_engines::duckdb::local_store::lake::LakeSecret;

use super::LakeError;
use super::location::{Location, Store};
use crate::cloud_auth::{aws, gcp};
use crate::notebook_security::workspace_keys::WorkspaceKeyStore;

const GCS_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_only";
/// The audience of an Azure Storage token.
pub const AZURE_SCOPE: &str = "https://storage.azure.com/.default";

/// How a source signs in. Holds no secret: a stored one is found in the OS
/// credential store under the source's id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum SignIn {
    /// Public data, or a local file.
    #[default]
    None,
    /// A public S3 bucket, which still has a region.
    S3Public { region: String },
    /// The AWS profile named here, or the default credential chain.
    AwsProfile {
        #[serde(default)]
        profile: Option<String>,
        region: String,
    },
    /// An access key for S3, or for another store at `endpoint`.
    AccessKey {
        key_id: String,
        region: String,
        /// `host` or `host:port`; empty is AWS.
        #[serde(default)]
        endpoint: String,
        /// Off only for a store reached without TLS.
        #[serde(default = "yes")]
        tls: bool,
    },
    /// Google Application Default Credentials.
    GoogleDefault,
    /// A Google HMAC key.
    GoogleHmac { key_id: String },
    /// An Entra account already signed in to SQLLY.
    AzureAccount { account_id: String },
    /// An Azure SAS token.
    AzureSas,
}

fn yes() -> bool {
    true
}

impl SignIn {
    /// Whether a secret has to be typed in and stored.
    pub fn stores_secret(&self) -> bool {
        matches!(
            self,
            Self::AccessKey { .. } | Self::GoogleHmac { .. } | Self::AzureSas
        )
    }

    pub fn fits(&self, store: Store) -> bool {
        match self {
            Self::None => true,
            Self::S3Public { .. } | Self::AwsProfile { .. } | Self::AccessKey { .. } => {
                store == Store::S3
            }
            Self::GoogleDefault | Self::GoogleHmac { .. } => store == Store::Gcs,
            Self::AzureAccount { .. } | Self::AzureSas => store == Store::Azure,
        }
    }
}

/// A credential in memory, ready for DuckDB and for a list request. `Debug`
/// never prints it.
#[derive(Clone)]
pub enum Credential {
    Public,
    S3Public {
        region: String,
    },
    Aws {
        credentials: Credentials,
        region: String,
        endpoint: String,
        tls: bool,
    },
    GoogleToken(String),
    GoogleHmac(Credentials),
    AzureToken(String),
    AzureSas(String),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Public | Self::S3Public { .. } => "Public",
            Self::Aws { .. } => "Aws(..)",
            Self::GoogleToken(_) => "GoogleToken(..)",
            Self::GoogleHmac(_) => "GoogleHmac(..)",
            Self::AzureToken(_) => "AzureToken(..)",
            Self::AzureSas(_) => "AzureSas(..)",
        })
    }
}

/// Host characters only, so an endpoint cannot carry a path or a user name.
pub fn is_endpoint(text: &str) -> bool {
    text.is_empty()
        || (url::Url::parse(&format!("https://{text}")).is_ok_and(|url| {
            url.path() == "/" && url.username().is_empty() && url.query().is_none()
        }) && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']')))
}

fn stored(keys: &dyn WorkspaceKeyStore, source_id: &str) -> Result<String, LakeError> {
    keys.load(source_id)
        .map_err(|e| LakeError::Message(e.message()))?
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| {
            LakeError::Message(DisplayMessage::new(
                "workbench.lakehouse.secret_missing",
                "The key for this source is not in the system keychain. Remove the source and add it again.",
            ))
        })
}

/// Resolve `sign_in` now. `azure_token` is the token the app minted for
/// [`SignIn::AzureAccount`].
pub async fn resolve(
    sign_in: &SignIn,
    source_id: &str,
    keys: &dyn WorkspaceKeyStore,
    azure_token: Option<String>,
) -> Result<Credential, LakeError> {
    match sign_in {
        SignIn::None => Ok(Credential::Public),
        SignIn::S3Public { region } => Ok(Credential::S3Public {
            region: region.clone(),
        }),
        SignIn::AwsProfile { profile, region } => Ok(Credential::Aws {
            credentials: aws::load_credentials(region, profile.as_deref())
                .await
                .map_err(|e| LakeError::Message(e.message()))?,
            region: region.clone(),
            endpoint: String::new(),
            tls: true,
        }),
        SignIn::AccessKey {
            key_id,
            region,
            endpoint,
            tls,
        } => Ok(Credential::Aws {
            credentials: Credentials::new(
                key_id,
                stored(keys, source_id)?,
                None,
                None,
                "sqlly-lakehouse",
            ),
            region: region.clone(),
            endpoint: endpoint.clone(),
            tls: *tls,
        }),
        SignIn::GoogleDefault => Ok(Credential::GoogleToken(
            gcp::mint_token(&[GCS_SCOPE])
                .await
                .map_err(|e| LakeError::Message(e.message()))?
                .value,
        )),
        SignIn::GoogleHmac { key_id } => Ok(Credential::GoogleHmac(Credentials::new(
            key_id,
            stored(keys, source_id)?,
            None,
            None,
            "sqlly-lakehouse",
        ))),
        SignIn::AzureAccount { .. } => azure_token.map(Credential::AzureToken).ok_or_else(|| {
            LakeError::Message(DisplayMessage::new(
                "workbench.lakehouse.azure_sign_in_needed",
                "Sign in to this Microsoft account again in Manage Connections.",
            ))
        }),
        SignIn::AzureSas => Ok(Credential::AzureSas(
            stored(keys, source_id)?
                .trim()
                .trim_start_matches('?')
                .to_string(),
        )),
    }
}

/// A place has at most this many scopes, and so secrets.
pub(super) const MAX_SECRETS: usize = 2;

pub(super) fn secret_name(relation: &str, at: usize) -> String {
    format!("sqlly_{relation}_{at}")
}

/// The temporary secrets that let DuckDB read `location`.
pub fn secrets(name: &str, location: &Location, credential: &Credential) -> Vec<LakeSecret> {
    let (kind, fields): (&'static str, Vec<(&'static str, String)>) = match (credential, location) {
        (
            Credential::Aws {
                credentials,
                region,
                endpoint,
                tls,
            },
            _,
        ) => {
            let mut fields = vec![
                ("KEY_ID", credentials.access_key_id().to_string()),
                ("SECRET", credentials.secret_access_key().to_string()),
                ("REGION", region.clone()),
            ];
            if let Some(token) = credentials.session_token() {
                fields.push(("SESSION_TOKEN", token.to_string()));
            }
            if !endpoint.is_empty() {
                fields.push(("ENDPOINT", endpoint.clone()));
                fields.push(("URL_STYLE", "path".to_string()));
                fields.push(("USE_SSL", tls.to_string()));
            }
            ("s3", fields)
        }
        (Credential::S3Public { region }, _) => ("s3", vec![("REGION", region.clone())]),
        (Credential::GoogleToken(token), _) => ("gcs", vec![("BEARER_TOKEN", token.clone())]),
        (Credential::GoogleHmac(key), _) => (
            "gcs",
            vec![
                ("KEY_ID", key.access_key_id().to_string()),
                ("SECRET", key.secret_access_key().to_string()),
            ],
        ),
        (Credential::AzureToken(token), Location::Azure { account, .. }) => (
            "azure",
            vec![
                ("PROVIDER", "access_token".to_string()),
                ("ACCOUNT_NAME", account.clone()),
                ("ACCESS_TOKEN", token.clone()),
            ],
        ),
        (Credential::AzureSas(sas), Location::Azure { account, .. }) => (
            "azure",
            vec![(
                "CONNECTION_STRING",
                format!(
                    "BlobEndpoint=https://{account}.blob.core.windows.net;{}={sas}",
                    "SharedAccessSignature"
                ),
            )],
        ),
        (Credential::Public, Location::Azure { account, .. }) => (
            "azure",
            vec![
                ("PROVIDER", "config".to_string()),
                ("ACCOUNT_NAME", account.clone()),
            ],
        ),
        _ => return Vec::new(),
    };
    location
        .scopes()
        .into_iter()
        .enumerate()
        .map(|(at, scope)| LakeSecret {
            name: secret_name(name, at),
            kind,
            scope,
            fields: fields.clone(),
        })
        .collect()
}

/// SigV4 headers for a list request with an empty body.
pub(super) fn signed_headers(
    url: &str,
    credentials: &Credentials,
    region: &str,
    now: SystemTime,
) -> Result<Vec<(String, String)>, LakeError> {
    // S3 wants the hash of the body as a header; this is the one of nothing.
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let own = [("x-amz-content-sha256", EMPTY)];
    let mut headers = aws::sign_api_request(
        aws::ApiRequest {
            method: "GET",
            url,
            headers: &own,
            body: b"",
            service: "s3",
            region,
        },
        credentials,
        now,
    )
    .map_err(|e| LakeError::Message(e.message()))?;
    headers.push((own[0].0.to_string(), own[0].1.to_string()));
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notebook_security::workspace_keys::MemoryWorkspaceKeys;

    #[tokio::test]
    async fn a_public_bucket_is_read_in_its_own_region_without_a_key() {
        let sign_in = SignIn::S3Public {
            region: "eu-west-1".into(),
        };
        let keys = MemoryWorkspaceKeys::default();
        let credential = resolve(&sign_in, "one", &keys, None).await.unwrap();
        let location = Location::parse("s3://b/k").unwrap();
        let secrets = secrets("one", &location, &credential);
        assert_eq!(secrets[0].fields, [("REGION", "eu-west-1".to_string())]);
    }

    #[tokio::test]
    async fn a_stored_key_reaches_duckdb_and_nothing_that_is_saved_or_printed() {
        let keys = MemoryWorkspaceKeys::default();
        keys.store("one", "hunter2").unwrap();
        let sign_in = SignIn::AccessKey {
            key_id: "AKIA".into(),
            region: "eu-west-1".into(),
            endpoint: "minio.local:9000".into(),
            tls: false,
        };
        assert!(!serde_json::to_string(&sign_in).unwrap().contains("hunter2"));
        let credential = resolve(&sign_in, "one", &keys, None).await.unwrap();
        assert!(!format!("{credential:?}").contains("hunter2"));
        let location = Location::parse("s3://b/k").unwrap();
        let secrets = secrets("one", &location, &credential);
        assert_eq!(secrets.len(), 1);
        assert_eq!(secrets[0].scope, "s3://b");
        assert!(secrets[0].fields.contains(&("SECRET", "hunter2".into())));
        assert!(secrets[0].fields.contains(&("USE_SSL", "false".into())));
        assert!(!format!("{secrets:?}").contains("hunter2"));
        assert!(resolve(&sign_in, "other", &keys, None).await.is_err());
        // Every secret can be taken back by name.
        for uri in ["s3://b/k", "gs://b/k", "abfss://c@a.dfs.core.windows.net/k"] {
            assert!(Location::parse(uri).unwrap().scopes().len() <= MAX_SECRETS);
        }
    }

    #[test]
    fn an_endpoint_is_a_host_only() {
        for good in ["", "minio.local:9000", "s3.example.com", "[::1]:9000"] {
            assert!(is_endpoint(good), "{good}");
        }
        for bad in ["a/b", "user@host", "host?x", "https://host", "ho st"] {
            assert!(!is_endpoint(bad), "{bad}");
        }
    }

    #[test]
    fn signing_a_list_request_covers_the_body_hash() {
        let credentials = Credentials::new("AKIA", "s", None, None, "test");
        let headers = signed_headers(
            "https://b.s3.eu-west-1.amazonaws.com/?list-type=2",
            &credentials,
            "eu-west-1",
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        let authorization = &headers
            .iter()
            .find(|(name, _)| name == "authorization")
            .unwrap()
            .1;
        assert!(authorization.contains("x-amz-content-sha256"));
        assert!(authorization.contains("/eu-west-1/s3/aws4_request"));
    }
}

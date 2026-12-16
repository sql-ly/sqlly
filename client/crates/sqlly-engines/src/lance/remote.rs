//! Cloud and managed LanceDB profiles → the adapter's read-only remote open.
//!
//! Secret references are resolved here, at connect time, straight from the
//! OS credential store into [`SecretString`]s that live only for the open
//! call; nothing resolved is logged, stored or echoed in an error.

use std::time::Duration;

use sqlly_core::lance_remote::{LanceRemoteConfig, LanceRemoteCredentials, LanceRemoteProvider};
use sqlly_core::{ConnectionProfile, DatabaseType, SecretRef, StudioError, StudioResult};
use sqlly_lance::ConnectionKind;
use sqlly_lance::LanceError;
use sqlly_lance::remote::{
    ManagedOptions, ManagedTls, ObjectStoreCredentials, ObjectStoreOptions, RemoteAccess,
    RemoteFailure, RemoteOpenRequest, SecretString, parse_remote_uri,
};

/// Resolve one keyring reference. The error names which secret is missing,
/// never its value; an empty reference means it was never entered (or the
/// profile was duplicated/imported and must be re-entered).
fn resolve(secret_ref: &SecretRef, what: &str) -> StudioResult<SecretString> {
    if secret_ref.is_empty_in_memory() {
        return Err(StudioError::Authentication(format!(
            "The {what} for this cloud connection has not been entered; edit the connection and enter it"
        )));
    }
    secret_ref.resolve().map(SecretString::from).map_err(|_| {
        StudioError::Authentication(format!(
            "The {what} for this cloud connection could not be read from the system credential store; edit the connection and enter it again"
        ))
    })
}

fn object_store_credentials(
    credentials: &LanceRemoteCredentials,
) -> StudioResult<ObjectStoreCredentials> {
    Ok(match credentials {
        LanceRemoteCredentials::Ambient => ObjectStoreCredentials::Ambient,
        LanceRemoteCredentials::AwsProfile { profile } => ObjectStoreCredentials::AwsProfile {
            profile: profile.clone(),
        },
        LanceRemoteCredentials::AwsAccessKey {
            access_key_id,
            secret_ref,
            session_token_ref,
        } => ObjectStoreCredentials::AwsAccessKey {
            access_key_id: access_key_id.clone(),
            secret_access_key: resolve(secret_ref, "AWS secret access key")?,
            session_token: session_token_ref
                .as_ref()
                .filter(|token| !token.is_empty_in_memory())
                .map(|token| resolve(token, "AWS session token"))
                .transpose()?,
        },
        LanceRemoteCredentials::AzureCli => ObjectStoreCredentials::AzureCli,
        LanceRemoteCredentials::AzureAccountKey { secret_ref } => {
            ObjectStoreCredentials::AzureAccountKey {
                account_key: resolve(secret_ref, "Azure account key")?,
            }
        }
        LanceRemoteCredentials::AzureSasToken { secret_ref } => {
            ObjectStoreCredentials::AzureSasToken {
                sas_token: resolve(secret_ref, "Azure SAS token")?,
            }
        }
        LanceRemoteCredentials::GcsServiceAccountFile { path } => {
            ObjectStoreCredentials::GcsServiceAccountFile { path: path.clone() }
        }
        LanceRemoteCredentials::GcsServiceAccountKey { secret_ref } => {
            ObjectStoreCredentials::GcsServiceAccountKey {
                key_json: resolve(secret_ref, "Google service-account key")?,
            }
        }
        LanceRemoteCredentials::ApiKey { .. } => {
            return Err(StudioError::InvalidProfile(
                "An API key signs in to managed LanceDB only; choose an object-store sign-in method"
                    .into(),
            ));
        }
    })
}

fn timeout(profile: &ConnectionProfile) -> Option<Duration> {
    (profile.timeout_seconds > 0).then(|| Duration::from_secs(profile.timeout_seconds))
}

/// The adapter request for a validated cloud Lance profile.
pub(crate) fn open_request(profile: &ConnectionProfile) -> StudioResult<RemoteOpenRequest> {
    let validation = profile.validate_lance_remote();
    if !validation.is_empty() {
        return Err(StudioError::InvalidProfile(validation.join("; ")));
    }
    let config: &LanceRemoteConfig = profile
        .lance_remote
        .as_ref()
        .ok_or_else(|| StudioError::InvalidProfile("missing cloud settings".into()))?;
    let location = parse_remote_uri(&profile.server)
        .map_err(|error| StudioError::InvalidProfile(error.to_string()))?;
    let kind = match profile.database_type {
        DatabaseType::Lance => ConnectionKind::RawLance,
        _ => ConnectionKind::EmbeddedLanceDb,
    };
    let access = match config.provider {
        LanceRemoteProvider::Managed => {
            let LanceRemoteCredentials::ApiKey { secret_ref } = &config.credentials else {
                return Err(StudioError::InvalidProfile(
                    "Managed LanceDB connections sign in with an API key".into(),
                ));
            };
            RemoteAccess::Managed(ManagedOptions {
                api_key: resolve(secret_ref, "LanceDB API key")?,
                region: config.region.clone().unwrap_or_default(),
                host_override: config.endpoint.clone(),
                tls: ManagedTls {
                    ca_file: profile.tls_ca_file.clone(),
                    client_cert_file: profile.tls_client_cert_file.clone(),
                    client_key_file: profile.tls_client_key_file.clone(),
                },
                timeout: timeout(profile),
            })
        }
        LanceRemoteProvider::S3 | LanceRemoteProvider::Azure | LanceRemoteProvider::Gcs => {
            RemoteAccess::ObjectStore(ObjectStoreOptions {
                region: config.region.clone(),
                endpoint: config.endpoint.clone(),
                allow_http: config.allow_http,
                azure_account: config.azure_account.clone(),
                credentials: object_store_credentials(&config.credentials)?,
                connect_timeout: timeout(profile),
            })
        }
    };
    Ok(RemoteOpenRequest {
        location,
        kind,
        access,
    })
}

/// Map a remote failure to the studio error the connection UI already
/// knows how to present. Messages are redacted by the adapter.
pub(crate) fn map_remote_error(error: LanceError) -> StudioError {
    match error {
        LanceError::Cancelled => StudioError::QueryCancelled,
        LanceError::Remote {
            failure: RemoteFailure::Authentication,
            ..
        } => StudioError::Authentication(error.to_string()),
        LanceError::Remote {
            failure: RemoteFailure::PermissionDenied,
            ..
        } => StudioError::PermissionDenied(error.to_string()),
        LanceError::Remote {
            failure: RemoteFailure::NotFound,
            ..
        } => StudioError::ObjectNotFound(error.to_string()),
        LanceError::Remote {
            failure: RemoteFailure::NotSupported,
            ..
        } => StudioError::CapabilityNotSupported(error.to_string()),
        LanceError::InvalidInput { .. } => StudioError::InvalidProfile(error.to_string()),
        other => StudioError::Connection(sqlly_lance::remote::redact_text(&other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::SecretProvider;

    fn s3_profile(credentials: LanceRemoteCredentials) -> ConnectionProfile {
        ConnectionProfile::lance_remote(
            "cloud",
            "s3://bucket/db",
            DatabaseType::LanceDb,
            LanceRemoteConfig {
                region: Some("us-east-1".into()),
                credentials,
                ..LanceRemoteConfig::for_provider(LanceRemoteProvider::S3)
            },
        )
        .unwrap()
    }

    #[test]
    fn resolved_secrets_never_reach_debug_or_errors() {
        let profile = s3_profile(LanceRemoteCredentials::AwsAccessKey {
            access_key_id: concat!("AKIA", "IOSFODNN7EXAMPLE").into(),
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "wJalrXUtnFEMI-hydrated-secret".into(),
            },
            session_token_ref: None,
        });
        let request = open_request(&profile).unwrap();
        let debug = format!("{request:?}");
        assert!(!debug.contains("wJalrXUtnFEMI"), "{debug}");
        assert!(debug.contains(concat!("AKIA", "IOSFODNN7EXAMPLE")));
    }

    #[test]
    fn missing_or_duplicated_secrets_ask_for_re_entry() {
        let profile = s3_profile(LanceRemoteCredentials::AwsAccessKey {
            access_key_id: concat!("AKIA", "IOSFODNN7EXAMPLE").into(),
            secret_ref: SecretRef::empty_in_memory(),
            session_token_ref: None,
        });
        let error = open_request(&profile).unwrap_err();
        assert!(matches!(error, StudioError::Authentication(_)));
        assert!(error.to_string().contains("AWS secret access key"));
        let missing_env = s3_profile(LanceRemoteCredentials::AwsAccessKey {
            access_key_id: concat!("AKIA", "IOSFODNN7EXAMPLE").into(),
            secret_ref: SecretRef {
                provider: SecretProvider::Environment,
                key: "SQLLY_TEST_LANCE_SECRET_THAT_IS_NOT_SET".into(),
            },
            session_token_ref: None,
        });
        assert!(matches!(
            open_request(&missing_env).unwrap_err(),
            StudioError::Authentication(_)
        ));
    }

    #[test]
    fn profiles_map_to_typed_requests() {
        let profile = s3_profile(LanceRemoteCredentials::AwsProfile {
            profile: "analytics".into(),
        });
        let request = open_request(&profile).unwrap();
        assert_eq!(request.location.uri(), "s3://bucket/db");
        assert_eq!(request.kind, ConnectionKind::EmbeddedLanceDb);
        let RemoteAccess::ObjectStore(options) = request.access else {
            panic!("object store expected");
        };
        assert_eq!(options.region.as_deref(), Some("us-east-1"));
        assert_eq!(options.connect_timeout, Some(Duration::from_secs(30)));

        let managed = ConnectionProfile::lance_remote(
            "managed",
            "db://prod",
            DatabaseType::LanceDb,
            LanceRemoteConfig {
                region: Some("us-east-1".into()),
                credentials: LanceRemoteCredentials::ApiKey {
                    secret_ref: SecretRef {
                        provider: SecretProvider::InMemory,
                        key: concat!("sk_", "live_hydrated").into(),
                    },
                },
                ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
            },
        )
        .unwrap();
        let request = open_request(&managed).unwrap();
        assert!(request.location.is_managed());
        assert!(!format!("{request:?}").contains(concat!("sk_", "live_hydrated")));
    }

    /// Plain HTTP for a managed host exists only as a test-only adapter
    /// path; a saved profile asking for it is refused, even on loopback
    /// with the object-store plain-HTTP switch turned on.
    #[tokio::test]
    async fn saved_managed_profiles_cannot_use_plain_http() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let profile = ConnectionProfile::lance_remote(
            "managed",
            "db://prod",
            DatabaseType::LanceDb,
            LanceRemoteConfig {
                region: Some("us-east-1".into()),
                endpoint: Some(host),
                allow_http: true,
                credentials: LanceRemoteCredentials::ApiKey {
                    secret_ref: SecretRef {
                        provider: SecretProvider::InMemory,
                        key: concat!("sk_", "live_hydrated").into(),
                    },
                },
                ..LanceRemoteConfig::for_provider(LanceRemoteProvider::Managed)
            },
        );
        let refused = match profile.map_err(StudioError::InvalidProfile) {
            Err(error) => error,
            Ok(profile) => match open_request(&profile) {
                Err(error) => error,
                Ok(request) => match sqlly_lance::LanceAdapter::open_remote(
                    request,
                    &tokio_util::sync::CancellationToken::new(),
                )
                .await
                {
                    Ok(_) => panic!("a saved managed profile opened over plain HTTP"),
                    Err(error) => map_remote_error(error),
                },
            },
        };
        assert!(
            matches!(refused, StudioError::InvalidProfile(_)),
            "{refused:?}"
        );
        assert!(
            !refused
                .to_string()
                .contains(concat!("sk_", "live_hydrated"))
        );
        drop(listener);
    }

    #[test]
    fn core_and_adapter_normalizers_agree() {
        for input in [
            " S3://bucket//a/t.lance/ ",
            "s3://bucket.lance",
            "gcs://bucket_1/db",
            "azure://container1/db",
            "abfss://data@ACCT.dfs.core.windows.net",
            "abfss://data@ACCT.dfs.core.windows.net/x",
            "abfss://data@ACCT.dfs.core.windows.net/t.lance/",
            "abfss://data@bucket.lance",
            "db://prod",
        ] {
            let (_, core) = sqlly_core::lance_remote::normalize_lance_remote_uri(input).unwrap();
            let adapter = parse_remote_uri(input).unwrap();
            assert_eq!(core, adapter.uri(), "{input}");
            assert_eq!(
                sqlly_core::lance_remote::is_raw_dataset_uri(&core),
                adapter.names_raw_dataset(),
                "raw-dataset classification diverged for {input}"
            );
        }
        for input in [
            "s3://bucket/x?sig=1",
            "s3a://bucket/x",
            "db://a/b",
            "s3://k:s@bucket/x",
            "abfss://data/x",
            "abfss://a@b@acct.dfs.core.windows.net/x",
            "abfss://user:pass@acct.dfs.core.windows.net/x",
        ] {
            assert!(
                sqlly_core::lance_remote::normalize_lance_remote_uri(input).is_err(),
                "core accepted {input}"
            );
            assert!(parse_remote_uri(input).is_err(), "adapter accepted {input}");
        }
    }
}

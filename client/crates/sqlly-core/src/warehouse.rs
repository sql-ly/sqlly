//! Secret-free settings and sign-in choices for the cloud warehouses:
//! Snowflake, BigQuery, Databricks SQL and Amazon Redshift.
//!
//! Secret values never appear here. Keys, tokens and client secrets are
//! [`SecretRef`]s into the OS credential store; `InMemory` references exist
//! only on runtime clones, as for SQL-login passwords.
//!
//! Pure: no file system, keyring or network access.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sqlly_lang::sqlmodel::DatabaseType;

use crate::connection::SecretRef;

/// Engine settings carried by `ConnectionProfile::warehouse`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "engine", rename_all = "snake_case")]
pub enum WarehouseSettings {
    Snowflake(SnowflakeSettings),
    BigQuery(BigQuerySettings),
    Databricks(DatabricksSettings),
    Redshift(RedshiftSettings),
}

/// The profile's `server` is the account host
/// (`<org>-<account>.snowflakecomputing.com`) and `database` the default
/// database. Names are sent exactly as typed: Snowflake matches them
/// case-sensitively in API requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SnowflakeSettings {
    pub warehouse: Option<String>,
    pub role: Option<String>,
    pub schema: Option<String>,
    /// Optional `QUERY_TAG` attached to every statement for FinOps cost attribution.
    pub query_tag: Option<String>,
}

/// The profile's `server` is the API host (`bigquery.googleapis.com`) and
/// `database` the default data project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BigQuerySettings {
    /// Project that runs, and pays for, the jobs.
    pub billing_project: String,
    pub default_dataset: Option<String>,
    /// More projects to list in the explorer.
    pub extra_projects: Vec<String>,
    pub location: Option<String>,
    /// Server-enforced cap per job; `None` is an explicit "no cap".
    pub maximum_bytes_billed: Option<u64>,
    /// List price the user confirmed for estimates, in US cents per TiB;
    /// `None` shows bytes only.
    pub cents_per_tib: Option<u32>,
    /// Whether BigQuery may serve cached results; `None` defaults to `true`.
    pub use_query_cache: Option<bool>,
    /// Optional custom job labels (`key`, `value`) sent alongside `client: sqlly`.
    pub labels: Vec<(String, String)>,
    /// Request `drive.readonly` OAuth scope so Google Sheets external tables work.
    pub include_drive_scope: bool,
    /// Enable BigQuery sessions (`createSession` / `session_id`) so temporary
    /// tables and session variables survive across runs in the same tab.
    #[serde(default)]
    pub use_session: bool,
}

/// 100 GiB.
pub const DEFAULT_MAXIMUM_BYTES_BILLED: u64 = 100 * 1024 * 1024 * 1024;

impl Default for BigQuerySettings {
    fn default() -> Self {
        Self {
            billing_project: String::new(),
            default_dataset: None,
            extra_projects: Vec::new(),
            location: None,
            maximum_bytes_billed: Some(DEFAULT_MAXIMUM_BYTES_BILLED),
            cents_per_tib: None,
            use_query_cache: None,
            labels: Vec::new(),
            include_drive_scope: false,
            use_session: false,
        }
    }
}

/// The profile's `server` is the workspace host and `database` the default
/// Unity Catalog catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabricksSettings {
    pub warehouse_id: String,
    pub schema: Option<String>,
    /// Let a run start a stopped warehouse without asking first.
    pub start_without_asking: bool,
}

/// The profile's `server`, `port` and `database` are the ordinary wire
/// address. The deployment is needed for IAM sign-in and monitoring.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedshiftSettings {
    pub deployment: RedshiftDeployment,
    pub region: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RedshiftDeployment {
    /// Work it out from the endpoint host name.
    #[default]
    Detect,
    Provisioned {
        cluster_id: String,
    },
    Serverless {
        workgroup: String,
    },
}

impl WarehouseSettings {
    /// Default settings for `engine`; `None` when it is not a warehouse.
    pub fn default_for(engine: DatabaseType) -> Option<Self> {
        match engine {
            DatabaseType::Snowflake => Some(Self::Snowflake(Default::default())),
            DatabaseType::BigQuery => Some(Self::BigQuery(Default::default())),
            DatabaseType::Databricks => Some(Self::Databricks(Default::default())),
            DatabaseType::Redshift => Some(Self::Redshift(Default::default())),
            _ => None,
        }
    }

    pub fn engine(&self) -> DatabaseType {
        match self {
            Self::Snowflake(_) => DatabaseType::Snowflake,
            Self::BigQuery(_) => DatabaseType::BigQuery,
            Self::Databricks(_) => DatabaseType::Databricks,
            Self::Redshift(_) => DatabaseType::Redshift,
        }
    }
}

/// Sign-ins only the warehouses and Azure Data Explorer have. Databricks and Snowflake access tokens
/// use `AuthenticationType::AuthToken`; a Redshift password uses `SqlLogin`.
/// Whatever bearer token these produce rides in
/// `ConnectionProfile::runtime_cloud_iam_token` and is never persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum WarehouseAuth {
    /// Snowflake key pair. `passphrase_ref` is empty for an unencrypted key.
    SnowflakeKeyPair {
        username: String,
        key_path: PathBuf,
        #[serde(default = "SecretRef::empty_in_memory")]
        passphrase_ref: SecretRef,
    },
    /// Browser sign-in with PKCE for Snowflake, Databricks or BigQuery. An
    /// empty `client_id` means the engine's documented built-in client
    /// (`LOCAL_APPLICATION` on Snowflake, `databricks-cli` on Databricks).
    /// `impersonate` is an optional Google service-account email for BigQuery
    /// browser sign-in impersonation.
    BrowserOAuth {
        #[serde(default)]
        client_id: String,
        /// Fixed loopback port for a registered redirect URL; `None` = any.
        #[serde(default)]
        redirect_port: Option<u16>,
        #[serde(default = "SecretRef::empty_in_memory")]
        client_secret_ref: SecretRef,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        impersonate: Option<String>,
    },
    /// Databricks service principal.
    ClientCredentials {
        client_id: String,
        #[serde(default = "SecretRef::empty_in_memory")]
        secret_ref: SecretRef,
    },
    /// Google Application Default Credentials, read in place.
    GoogleDefault {
        #[serde(default)]
        impersonate: Option<String>,
    },
    /// A Google service-account key file. The path is not a secret.
    GoogleServiceAccountFile {
        path: PathBuf,
        #[serde(default)]
        impersonate: Option<String>,
    },
    /// Temporary Redshift credentials from local AWS credentials. An empty
    /// `db_user` maps the IAM identity itself.
    RedshiftIam {
        #[serde(default)]
        profile: Option<String>,
        #[serde(default)]
        db_user: String,
    },
    /// Azure Data Explorer with the account `az login` signed in. An empty
    /// `tenant` uses the CLI's current one.
    AzureCli {
        #[serde(default)]
        tenant: String,
    },
    /// Azure Data Explorer with the managed identity of the Azure machine
    /// SQLLY runs on. An empty `client_id` is the system-assigned identity.
    AzureManagedIdentity {
        #[serde(default)]
        client_id: String,
    },
    /// Azure Data Explorer with an Entra application and its client secret.
    AzureServicePrincipal {
        tenant: String,
        client_id: String,
        #[serde(default = "SecretRef::empty_in_memory")]
        secret_ref: SecretRef,
    },
    /// Azure Data Explorer with an Entra application and a certificate. The
    /// PEM file at `path` holds the certificate and its private key;
    /// `passphrase_ref` is empty for an unencrypted key.
    AzureServicePrincipalCertificate {
        tenant: String,
        client_id: String,
        path: PathBuf,
        #[serde(default = "SecretRef::empty_in_memory")]
        passphrase_ref: SecretRef,
    },
}

impl WarehouseAuth {
    /// The sign-in a new `engine` profile starts with. `None` when that is an
    /// ordinary one: an access token on Databricks, a password on Redshift.
    pub fn default_for(engine: DatabaseType) -> Option<Self> {
        match engine {
            DatabaseType::Snowflake => Some(Self::BrowserOAuth {
                client_id: String::new(),
                redirect_port: None,
                client_secret_ref: SecretRef::empty_in_memory(),
                impersonate: None,
            }),
            DatabaseType::BigQuery => Some(Self::GoogleDefault { impersonate: None }),
            _ => None,
        }
    }

    /// Short stable name of the method, for grouping and the relay payload.
    pub fn method(&self) -> &'static str {
        match self {
            Self::SnowflakeKeyPair { .. } => "snowflake-key-pair",
            Self::BrowserOAuth { .. } => "browser-oauth",
            Self::ClientCredentials { .. } => "client-credentials",
            Self::GoogleDefault { .. } => "google-default",
            Self::GoogleServiceAccountFile { .. } => "google-service-account-file",
            Self::RedshiftIam { .. } => "redshift-iam",
            Self::AzureCli { .. } => "azure-cli",
            Self::AzureManagedIdentity { .. } => "azure-managed-identity",
            Self::AzureServicePrincipal { .. } => "azure-service-principal",
            Self::AzureServicePrincipalCertificate { .. } => "azure-service-principal-certificate",
        }
    }

    pub fn supports(&self, engine: DatabaseType) -> bool {
        match self {
            Self::SnowflakeKeyPair { .. } => engine == DatabaseType::Snowflake,
            Self::BrowserOAuth { .. } => matches!(
                engine,
                DatabaseType::Snowflake | DatabaseType::Databricks | DatabaseType::BigQuery
            ),
            Self::ClientCredentials { .. } => engine == DatabaseType::Databricks,
            Self::GoogleDefault { .. } | Self::GoogleServiceAccountFile { .. } => {
                engine == DatabaseType::BigQuery
            }
            Self::RedshiftIam { .. } => engine == DatabaseType::Redshift,
            Self::AzureCli { .. }
            | Self::AzureManagedIdentity { .. }
            | Self::AzureServicePrincipal { .. }
            | Self::AzureServicePrincipalCertificate { .. } => engine == DatabaseType::Kusto,
        }
    }

    /// Which Azure identity this names, for telling two sign-ins to one
    /// cluster apart. `None` for the other engines' sign-ins. Holds no secret.
    pub fn azure_identity(&self) -> Option<String> {
        let part = |text: &str| {
            let text = text.trim().to_ascii_lowercase();
            format!("{}:{text}", text.len())
        };
        let identity = match self {
            Self::AzureCli { tenant } => part(tenant),
            Self::AzureManagedIdentity { client_id } => part(client_id),
            Self::AzureServicePrincipal {
                tenant, client_id, ..
            }
            | Self::AzureServicePrincipalCertificate {
                tenant, client_id, ..
            } => format!("{}|{}", part(tenant), part(client_id)),
            _ => return None,
        };
        Some(format!("{}:{identity}", self.method()))
    }

    pub fn username(&self) -> Option<&str> {
        match self {
            Self::SnowflakeKeyPair { username, .. } => Some(username),
            Self::RedshiftIam { db_user, .. } if !db_user.is_empty() => Some(db_user),
            Self::AzureManagedIdentity { client_id }
            | Self::AzureServicePrincipal { client_id, .. }
            | Self::AzureServicePrincipalCertificate { client_id, .. }
                if !client_id.is_empty() =>
            {
                Some(client_id)
            }
            _ => None,
        }
    }

    /// The stored secret behind this sign-in, if it has one.
    pub fn secret_ref(&self) -> Option<&SecretRef> {
        match self {
            Self::SnowflakeKeyPair { passphrase_ref, .. } => Some(passphrase_ref),
            Self::BrowserOAuth {
                client_secret_ref, ..
            } => Some(client_secret_ref),
            Self::ClientCredentials { secret_ref, .. }
            | Self::AzureServicePrincipal { secret_ref, .. } => Some(secret_ref),
            Self::AzureServicePrincipalCertificate { passphrase_ref, .. } => Some(passphrase_ref),
            Self::GoogleDefault { .. }
            | Self::GoogleServiceAccountFile { .. }
            | Self::RedshiftIam { .. }
            | Self::AzureCli { .. }
            | Self::AzureManagedIdentity { .. } => None,
        }
    }

    pub fn secret_ref_mut(&mut self) -> Option<&mut SecretRef> {
        match self {
            Self::SnowflakeKeyPair { passphrase_ref, .. } => Some(passphrase_ref),
            Self::BrowserOAuth {
                client_secret_ref, ..
            } => Some(client_secret_ref),
            Self::ClientCredentials { secret_ref, .. }
            | Self::AzureServicePrincipal { secret_ref, .. } => Some(secret_ref),
            Self::AzureServicePrincipalCertificate { passphrase_ref, .. } => Some(passphrase_ref),
            Self::GoogleDefault { .. }
            | Self::GoogleServiceAccountFile { .. }
            | Self::RedshiftIam { .. }
            | Self::AzureCli { .. }
            | Self::AzureManagedIdentity { .. } => None,
        }
    }

    /// The same choice with its secret reference emptied, so a duplicated or
    /// exported profile asks again.
    pub fn without_secrets(&self) -> Self {
        let mut copy = self.clone();
        if let Some(secret) = copy.secret_ref_mut() {
            *secret = SecretRef::empty_in_memory();
        }
        copy
    }
}

/// Whether `host` belongs to `engine`'s service, so a bearer token may be
/// sent to it. Case-insensitive; a trailing dot, a port, a path or user
/// information never matches.
pub fn is_warehouse_host(engine: DatabaseType, host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
    {
        return false;
    }
    let suffixes: &[&str] = match engine {
        DatabaseType::Snowflake => &[
            ".snowflakecomputing.com",
            ".snowflakecomputing.cn",
            ".snowflakecomputing.us",
        ],
        DatabaseType::BigQuery => return host == "bigquery.googleapis.com",
        DatabaseType::Databricks => &[
            ".cloud.databricks.com",
            ".azuredatabricks.net",
            ".gcp.databricks.com",
            ".cloud.databricks.us",
            ".databricks.azure.us",
            ".databricks.azure.cn",
        ],
        DatabaseType::Redshift => &[
            ".redshift.amazonaws.com",
            ".redshift-serverless.amazonaws.com",
            ".redshift.amazonaws.com.cn",
            ".redshift-serverless.amazonaws.com.cn",
        ],
        _ => return false,
    };
    suffixes
        .iter()
        .any(|suffix| host.len() > suffix.len() && host.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_only_go_to_the_engines_own_hosts() {
        use DatabaseType::{BigQuery, Databricks, Redshift, Snowflake};
        for (engine, good) in [
            (Snowflake, "org-acct.snowflakecomputing.com"),
            (Snowflake, "ORG-ACCT.SnowflakeComputing.com"),
            (BigQuery, "bigquery.googleapis.com"),
            (Databricks, "adb-123.4.azuredatabricks.net"),
            (Databricks, "dbc-1.cloud.databricks.com"),
            (Redshift, "c.abc.us-east-1.redshift.amazonaws.com"),
            (Redshift, "w.1.us-east-1.redshift-serverless.amazonaws.com"),
        ] {
            assert!(is_warehouse_host(engine, good), "{good}");
        }
        for (engine, bad) in [
            (Snowflake, ""),
            (Snowflake, ".snowflakecomputing.com"),
            (Snowflake, "snowflakecomputing.com.evil.test"),
            (Snowflake, "evilsnowflakecomputing.com"),
            (Snowflake, "evil.test/x.snowflakecomputing.com"),
            (Snowflake, "evil.test#.snowflakecomputing.com"),
            (Snowflake, "a@b.snowflakecomputing.com"),
            (Snowflake, "a.snowflakecomputing.com:8443"),
            (BigQuery, "x.bigquery.googleapis.com"),
            (Databricks, "a.snowflakecomputing.com"),
            (DatabaseType::Postgres, "a.snowflakecomputing.com"),
        ] {
            assert!(!is_warehouse_host(engine, bad), "{bad}");
        }
    }

    #[test]
    fn duplicating_a_sign_in_drops_its_secret() {
        let auth = WarehouseAuth::ClientCredentials {
            client_id: "app".into(),
            secret_ref: SecretRef {
                provider: crate::connection::SecretProvider::InMemory,
                key: "hush".into(),
            },
        };
        let copy = auth.without_secrets();
        assert_eq!(copy.secret_ref(), Some(&SecretRef::empty_in_memory()));
        assert!(!format!("{copy:?}").contains("hush"));
    }

    #[test]
    fn missing_bigquery_settings_keep_the_spend_cap() {
        let settings: WarehouseSettings =
            serde_json::from_str(r#"{"engine":"big_query","billing_project":"p"}"#).unwrap();
        let WarehouseSettings::BigQuery(settings) = settings else {
            panic!("expected BigQuery settings");
        };
        assert_eq!(
            settings.maximum_bytes_billed,
            Some(DEFAULT_MAXIMUM_BYTES_BILLED)
        );
        assert!(!settings.use_session);
    }

    #[test]
    fn browser_oauth_impersonate_round_trips_and_omits_when_none() {
        let plain = WarehouseAuth::BrowserOAuth {
            client_id: "cid".into(),
            redirect_port: None,
            client_secret_ref: SecretRef::empty_in_memory(),
            impersonate: None,
        };
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("impersonate"), "{json}");
        let decoded: WarehouseAuth = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, plain);

        let imp = WarehouseAuth::BrowserOAuth {
            client_id: "cid".into(),
            redirect_port: Some(8080),
            client_secret_ref: SecretRef::empty_in_memory(),
            impersonate: Some("sa@proj.iam.gserviceaccount.com".into()),
        };
        let json = serde_json::to_string(&imp).unwrap();
        assert!(json.contains("sa@proj.iam.gserviceaccount.com"), "{json}");
        let decoded: WarehouseAuth = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, imp);
    }
}

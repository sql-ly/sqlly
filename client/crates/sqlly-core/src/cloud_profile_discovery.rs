//! Zero-config local cloud profile auto-discovery for cloud data warehouses.
//!
//! Reads standard developer CLI and tool configurations on the local machine:
//! - Snowflake CLI (`~/.snowflake/connections.toml`)
//! - SnowSQL (`~/.snowsql/config`)
//! - dbt (`~/.dbt/profiles.yml`) for Snowflake, BigQuery, Databricks, and Redshift
//! - Databricks CLI (`~/.databrickscfg`)
//! - AWS CLI (`~/.aws/config`) for Redshift IAM profile discovery
//! - Google Cloud (`~/.config/gcloud/configurations/config_default` + ADC)
//!
//! Every parser has a pure `&str` entry point for deterministic unit testing.
//! Plaintext secrets (tokens, passwords, passphrases, client secrets) are never
//! placed into `ParsedConnectionUrl::password` or persisted into JSON; they are
//! only flagged via `ImportedConnection::had_password`, matching `tool_import.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use sqlly_lang::sqlmodel::DatabaseType;

use crate::DisplayMessage;
use crate::connection::{ConnectionEnvironment, SecretRef};
use crate::connection_url::ParsedConnectionUrl;
use crate::tool_import::{ImportedConnection, SkippedConnection, ToolImportPreview};
use crate::warehouse::{
    BigQuerySettings, DatabricksSettings, RedshiftDeployment, RedshiftSettings, SnowflakeSettings,
    WarehouseAuth, WarehouseSettings,
};
use crate::warehouse_url::BIGQUERY_HOST;

/// Which local configuration source a discovered cloud profile came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloudProfileSource {
    SnowflakeCli,
    SnowSql,
    Dbt,
    DatabricksCli,
    AwsCli,
    GoogleCloud,
}

impl CloudProfileSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::SnowflakeCli => "Snowflake CLI",
            Self::SnowSql => "SnowSQL",
            Self::Dbt => "dbt",
            Self::DatabricksCli => "Databricks CLI",
            Self::AwsCli => "AWS CLI",
            Self::GoogleCloud => "Google Cloud",
        }
    }
}

/// A single cloud warehouse connection discovered from a local tool config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredCloudProfile {
    pub source: CloudProfileSource,
    pub source_path: Option<PathBuf>,
    pub connection: ImportedConnection,
    pub notes: Vec<String>,
}

/// An AWS CLI named profile discovered from `~/.aws/config`, used for Redshift
/// IAM profile selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsProfileInfo {
    pub name: String,
    pub region: Option<String>,
    pub sso_start_url: Option<String>,
    pub role_arn: Option<String>,
}

/// Combined output of one or more local cloud profile discovery passes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloudDiscoveryResult {
    pub profiles: Vec<DiscoveredCloudProfile>,
    pub aws_profiles: Vec<AwsProfileInfo>,
    pub skipped: Vec<SkippedConnection>,
}

impl CloudDiscoveryResult {
    pub fn extend(&mut self, other: Self) {
        self.profiles.extend(other.profiles);
        self.aws_profiles.extend(other.aws_profiles);
        self.skipped.extend(other.skipped);
    }

    pub fn with_source_path(mut self, path: &Path) -> Self {
        for profile in &mut self.profiles {
            if profile.source_path.is_none() {
                profile.source_path = Some(path.to_path_buf());
            }
        }
        self
    }

    /// Converts discovered profiles into a [`ToolImportPreview`] compatible
    /// with [`crate::tool_import::preview_to_bundle`].
    pub fn to_import_preview(&self) -> ToolImportPreview {
        ToolImportPreview {
            kind: None,
            connections: self.profiles.iter().map(|p| p.connection.clone()).collect(),
            skipped: self.skipped.clone(),
            not_carried: Vec::new(),
            notes: Vec::new(),
        }
    }

    /// Consuming counterpart of [`Self::to_import_preview`].
    pub fn into_import_preview(self) -> ToolImportPreview {
        ToolImportPreview {
            kind: None,
            connections: self.profiles.into_iter().map(|p| p.connection).collect(),
            skipped: self.skipped,
            not_carried: Vec::new(),
            notes: Vec::new(),
        }
    }
}

/// Discover all local cloud warehouse profiles from the current user's standard
/// configuration directories (`~/.snowflake`, `~/.snowsql`, `~/.dbt`,
/// `~/.databrickscfg`, `~/.aws`, `~/.config/gcloud`).
pub fn discover_local_cloud_profiles() -> CloudDiscoveryResult {
    let mut result = CloudDiscoveryResult::default();
    let Some(home) = user_home_dir() else {
        return result;
    };

    result.extend(discover_from_home_with_env(&home, true));
    result
}

/// Discover all local cloud warehouse profiles rooted under `home`, without
/// reading process environment overrides. Ideal for deterministic tests.
pub fn discover_local_cloud_profiles_from_home(home: &Path) -> CloudDiscoveryResult {
    discover_from_home_with_env(home, false)
}

/// List named AWS CLI profiles from `~/.aws/config` (or `AWS_CONFIG_FILE`).
pub fn list_aws_profiles() -> Vec<AwsProfileInfo> {
    let path = std::env::var_os("AWS_CONFIG_FILE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| user_home_dir().map(|h| h.join(".aws").join("config")));
    let Some(path) = path else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    list_aws_profiles_from_str(&contents)
}

fn discover_from_home_with_env(home: &Path, use_env: bool) -> CloudDiscoveryResult {
    let mut result = CloudDiscoveryResult::default();

    // 1. Snowflake CLI (~/.snowflake/connections.toml)
    let sf_toml = home.join(".snowflake").join("connections.toml");
    if let Ok(contents) = std::fs::read_to_string(&sf_toml) {
        result.extend(parse_snowflake_connections_toml(&contents).with_source_path(&sf_toml));
    }

    // 2. SnowSQL (~/.snowsql/config)
    let snowsql_cfg = home.join(".snowsql").join("config");
    if let Ok(contents) = std::fs::read_to_string(&snowsql_cfg) {
        result.extend(parse_snowsql_config(&contents).with_source_path(&snowsql_cfg));
    }

    // 3. dbt (~/.dbt/profiles.yml or $DBT_PROFILES_DIR/profiles.yml)
    let dbt_path = if use_env {
        std::env::var_os("DBT_PROFILES_DIR")
            .filter(|v| !v.is_empty())
            .map(|dir| PathBuf::from(dir).join("profiles.yml"))
            .unwrap_or_else(|| home.join(".dbt").join("profiles.yml"))
    } else {
        home.join(".dbt").join("profiles.yml")
    };
    if let Ok(contents) = std::fs::read_to_string(&dbt_path) {
        result.extend(parse_dbt_profiles_yml(&contents).with_source_path(&dbt_path));
    }

    // 4. Databricks CLI (~/.databrickscfg or $DATABRICKS_CONFIG_FILE)
    let dbx_path = if use_env {
        std::env::var_os("DATABRICKS_CONFIG_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".databrickscfg"))
    } else {
        home.join(".databrickscfg")
    };
    if let Ok(contents) = std::fs::read_to_string(&dbx_path) {
        result.extend(parse_databricks_cfg(&contents).with_source_path(&dbx_path));
    }

    // 5. AWS CLI (~/.aws/config or $AWS_CONFIG_FILE)
    let aws_path = if use_env {
        std::env::var_os("AWS_CONFIG_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".aws").join("config"))
    } else {
        home.join(".aws").join("config")
    };
    if let Ok(contents) = std::fs::read_to_string(&aws_path) {
        result.aws_profiles = list_aws_profiles_from_str(&contents);
    }

    // 6. Google Cloud (~/.config/gcloud/configurations/config_<active> + ADC)
    let gcloud_dir = gcloud_config_dir(home, use_env);
    let active_name = std::fs::read_to_string(gcloud_dir.join("active_config"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "default".to_string());
    let gcloud_cfg = gcloud_dir
        .join("configurations")
        .join(format!("config_{active_name}"));
    if let Ok(contents) = std::fs::read_to_string(&gcloud_cfg) {
        let adc_from_env = use_env
            && std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS")
                .filter(|v| !v.is_empty())
                .is_some_and(|p| Path::new(&p).is_file());
        let adc_default = gcloud_dir
            .join("application_default_credentials.json")
            .is_file();
        result.extend(
            parse_gcloud_config(&contents, adc_from_env || adc_default)
                .with_source_path(&gcloud_cfg),
        );
    }

    result
}

fn gcloud_config_dir(home: &Path, use_env: bool) -> PathBuf {
    if use_env && let Some(dir) = std::env::var_os("CLOUDSDK_CONFIG").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    let unix_style = home.join(".config").join("gcloud");
    if unix_style.exists() {
        return unix_style;
    }
    if use_env && let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        let win_style = PathBuf::from(appdata).join("gcloud");
        if win_style.exists() {
            return win_style;
        }
    }
    unix_style
}

fn user_home_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(home));
    }
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(profile));
    }
    let drive = std::env::var_os("HOMEDRIVE")?;
    let path = std::env::var_os("HOMEPATH")?;
    let mut combined = drive;
    combined.push(path);
    Some(PathBuf::from(combined))
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(home) = user_home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

// ---------------------------------------------------------------------------
// Snowflake CLI (~/.snowflake/connections.toml) & SnowSQL (~/.snowsql/config)
// ---------------------------------------------------------------------------

/// Parse Snowflake CLI `connections.toml` (or `config.toml` containing
/// `[connections.<name>]` sections).
pub fn parse_snowflake_connections_toml(contents: &str) -> CloudDiscoveryResult {
    let sections = parse_ini_or_toml_sections(contents, false);
    let mut result = CloudDiscoveryResult::default();

    for (raw_section, fields) in sections {
        let Some(section) = raw_section else {
            continue;
        };
        let lower_section = section.to_ascii_lowercase();
        // Skip CLI metadata tables that do not describe connections.
        if lower_section == "cli" || lower_section.starts_with("cli.") {
            continue;
        }
        let conn_name = section
            .strip_prefix("connections.")
            .or_else(|| section.strip_prefix("Connections."))
            .unwrap_or(&section)
            .trim();
        if conn_name.is_empty() {
            continue;
        }

        let display_name = format!("Snowflake ({conn_name})");
        match build_snowflake_profile(
            &display_name,
            conn_name,
            &fields,
            CloudProfileSource::SnowflakeCli,
        ) {
            Ok(profile) => result.profiles.push(profile),
            Err(skip) => result.skipped.push(skip),
        }
    }

    result
}

/// Parse SnowSQL `~/.snowsql/config` INI file.
///
/// `[connections]` supplies defaults for named `[connections.<name>]` sections
/// and is also emitted as a connection if it specifies an `accountname` / `account`.
pub fn parse_snowsql_config(contents: &str) -> CloudDiscoveryResult {
    let sections = parse_ini_or_toml_sections(contents, true);
    let mut result = CloudDiscoveryResult::default();

    let defaults = sections
        .iter()
        .find(|(name, _)| {
            name.as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case("connections"))
        })
        .map(|(_, map)| map.clone())
        .unwrap_or_default();

    for (raw_section, fields) in sections {
        let Some(section) = raw_section else {
            continue;
        };
        let lower = section.to_ascii_lowercase();
        if lower == "connections" {
            if fields.contains_key("accountname")
                || fields.contains_key("account")
                || fields.contains_key("host")
            {
                match build_snowflake_profile(
                    "SnowSQL (default)",
                    "default",
                    &fields,
                    CloudProfileSource::SnowSql,
                ) {
                    Ok(profile) => result.profiles.push(profile),
                    Err(skip) => result.skipped.push(skip),
                }
            }
            continue;
        }
        let Some(conn_name) = section
            .strip_prefix("connections.")
            .or_else(|| section.strip_prefix("Connections."))
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let mut merged = defaults.clone();
        for (k, v) in fields {
            merged.insert(k, v);
        }

        let display_name = format!("SnowSQL ({conn_name})");
        match build_snowflake_profile(
            &display_name,
            conn_name,
            &merged,
            CloudProfileSource::SnowSql,
        ) {
            Ok(profile) => result.profiles.push(profile),
            Err(skip) => result.skipped.push(skip),
        }
    }

    result
}

fn build_snowflake_profile(
    display_name: &str,
    env_hint: &str,
    fields: &BTreeMap<String, String>,
    source: CloudProfileSource,
) -> Result<DiscoveredCloudProfile, SkippedConnection> {
    let raw_account = first_nonempty(fields, &["host", "account", "accountname"]);
    let Some(account) = raw_account else {
        return Err(SkippedConnection {
            name: display_name.to_string(),
            reason: DisplayMessage::new(
                "services.tool_import.skip_reasons.no_host",
                "missing Snowflake account",
            ),
        });
    };

    let server = normalize_snowflake_host(&account);
    let username = first_nonempty(fields, &["user", "username"]);
    let warehouse = first_nonempty(fields, &["warehouse", "warehousename"]);
    let role = first_nonempty(fields, &["role", "rolename"]);
    let database = first_nonempty(fields, &["database", "dbname"]);
    let schema = first_nonempty(fields, &["schema", "schemaname"]);
    let query_tag = first_nonempty(fields, &["query_tag"]);
    let key_path = first_nonempty(fields, &["private_key_file", "private_key_path"]);
    let authenticator = first_nonempty(fields, &["authenticator"]).map(|a| a.to_ascii_lowercase());

    let has_passphrase =
        first_nonempty(fields, &["private_key_file_pwd", "private_key_passphrase"]).is_some();
    let has_token_or_password = first_nonempty(fields, &["token", "pat", "password"]).is_some();

    let (warehouse_auth, had_password) = if let Some(path) = key_path {
        (
            Some(WarehouseAuth::SnowflakeKeyPair {
                username: username.clone().unwrap_or_default(),
                key_path: expand_tilde(&path),
                passphrase_ref: SecretRef::empty_in_memory(),
            }),
            has_passphrase,
        )
    } else if authenticator.as_deref() == Some("externalbrowser") {
        (
            Some(WarehouseAuth::BrowserOAuth {
                client_id: String::new(),
                redirect_port: None,
                client_secret_ref: SecretRef::empty_in_memory(),
                impersonate: None,
            }),
            false,
        )
    } else if authenticator.as_deref() == Some("programmatic_access_token") || has_token_or_password
    {
        // Token / PAT maps to ExportedAuthentication::AuthToken in preview_to_bundle.
        // Never copy the plaintext token into parsed.password.
        (None, true)
    } else {
        (
            Some(WarehouseAuth::BrowserOAuth {
                client_id: String::new(),
                redirect_port: None,
                client_secret_ref: SecretRef::empty_in_memory(),
                impersonate: None,
            }),
            false,
        )
    };

    let parsed = ParsedConnectionUrl {
        engine: DatabaseType::Snowflake,
        server,
        port: Some(443),
        database,
        username,
        password: None,
        encrypt: Some(true),
        warehouse: Some(WarehouseSettings::Snowflake(SnowflakeSettings {
            warehouse,
            role,
            schema,
            query_tag,
        })),
        warehouse_auth,
        ..Default::default()
    };

    Ok(DiscoveredCloudProfile {
        source,
        source_path: None,
        connection: ImportedConnection {
            name: display_name.to_string(),
            parsed,
            group: Some(source.label().to_string()),
            environment: infer_environment(env_hint),
            read_only: false,
            had_password,
            has_ssh_handler: false,
            ssh_tunnel: None,
            entra: false,
            group_color: None,
        },
        notes: Vec::new(),
    })
}

fn normalize_snowflake_host(raw: &str) -> String {
    let trimmed = strip_url_scheme_and_path(raw);
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with(".snowflakecomputing.com")
        || lower.ends_with(".snowflakecomputing.cn")
        || lower.ends_with(".snowflakecomputing.us")
    {
        trimmed
    } else {
        format!("{trimmed}.snowflakecomputing.com")
    }
}

// ---------------------------------------------------------------------------
// Databricks CLI (~/.databrickscfg)
// ---------------------------------------------------------------------------

/// Parse Databricks CLI `~/.databrickscfg` INI file.
pub fn parse_databricks_cfg(contents: &str) -> CloudDiscoveryResult {
    let sections = parse_ini_or_toml_sections(contents, true);
    let mut result = CloudDiscoveryResult::default();

    for (raw_section, fields) in sections {
        let Some(section) = raw_section else {
            continue;
        };
        let section = section.trim();
        if section.is_empty() {
            continue;
        }
        let display_name = format!("Databricks ({section})");
        let Some(raw_host) = first_nonempty(&fields, &["host"]) else {
            result.skipped.push(SkippedConnection {
                name: display_name,
                reason: DisplayMessage::new(
                    "services.tool_import.skip_reasons.no_host",
                    "missing Databricks host",
                ),
            });
            continue;
        };
        let server = strip_url_scheme_and_path(&raw_host);
        if server.is_empty() {
            result.skipped.push(SkippedConnection {
                name: display_name,
                reason: DisplayMessage::new(
                    "services.tool_import.skip_reasons.no_host",
                    "missing Databricks host",
                ),
            });
            continue;
        }

        let warehouse_id = first_nonempty(&fields, &["warehouse_id"])
            .or_else(|| {
                first_nonempty(&fields, &["http_path", "httppath"])
                    .and_then(|p| extract_databricks_warehouse_id(&p))
            })
            .unwrap_or_default();
        let auth_type = first_nonempty(&fields, &["auth_type"]).map(|s| s.to_ascii_lowercase());
        let client_id = first_nonempty(&fields, &["client_id"]);
        let has_token = first_nonempty(&fields, &["token"]).is_some();
        let has_client_secret = first_nonempty(&fields, &["client_secret"]).is_some();

        let (warehouse_auth, had_password) = match auth_type.as_deref() {
            Some("oauth-m2m") => (
                Some(WarehouseAuth::ClientCredentials {
                    client_id: client_id.unwrap_or_default(),
                    secret_ref: SecretRef::empty_in_memory(),
                }),
                has_client_secret,
            ),
            Some("databricks-cli" | "oauth-u2m" | "external-browser") => (
                Some(WarehouseAuth::BrowserOAuth {
                    client_id: client_id.unwrap_or_default(),
                    redirect_port: None,
                    client_secret_ref: SecretRef::empty_in_memory(),
                    impersonate: None,
                }),
                false,
            ),
            Some("pat") => (None, has_token),
            _ if client_id.is_some() && !has_token => (
                Some(WarehouseAuth::ClientCredentials {
                    client_id: client_id.unwrap_or_default(),
                    secret_ref: SecretRef::empty_in_memory(),
                }),
                has_client_secret,
            ),
            _ => (None, has_token),
        };

        let parsed = ParsedConnectionUrl {
            engine: DatabaseType::Databricks,
            server,
            port: Some(443),
            database: first_nonempty(&fields, &["catalog"]),
            username: None,
            password: None,
            encrypt: Some(true),
            warehouse: Some(WarehouseSettings::Databricks(DatabricksSettings {
                warehouse_id,
                schema: first_nonempty(&fields, &["schema"]),
                start_without_asking: false,
            })),
            warehouse_auth,
            ..Default::default()
        };

        result.profiles.push(DiscoveredCloudProfile {
            source: CloudProfileSource::DatabricksCli,
            source_path: None,
            connection: ImportedConnection {
                name: display_name,
                parsed,
                group: Some(CloudProfileSource::DatabricksCli.label().to_string()),
                environment: infer_environment(section),
                read_only: false,
                had_password,
                has_ssh_handler: false,
                ssh_tunnel: None,
                entra: false,
                group_color: None,
            },
            notes: Vec::new(),
        });
    }

    result
}

/// Extract a Databricks SQL warehouse id from an `http_path` like
/// `/sql/1.0/warehouses/abc123def456` or `/sql/1.0/endpoints/abc123def456`.
pub fn extract_databricks_warehouse_id(http_path: &str) -> Option<String> {
    let segments: Vec<&str> = http_path
        .trim()
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let idx = segments
        .iter()
        .position(|s| matches!(*s, "warehouses" | "endpoints"))?;
    segments
        .get(idx + 1)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// AWS CLI (~/.aws/config)
// ---------------------------------------------------------------------------

/// Parse AWS CLI `~/.aws/config` INI contents and list named profiles with
/// `region`, `sso_start_url`, and `role_arn` metadata.
pub fn list_aws_profiles_from_str(contents: &str) -> Vec<AwsProfileInfo> {
    let sections = parse_ini_or_toml_sections(contents, true);
    let mut profiles = Vec::new();

    for (raw_section, fields) in sections {
        let Some(section) = raw_section else {
            continue;
        };
        let trimmed = section.trim();
        let name = if trimmed.eq_ignore_ascii_case("default") {
            "default".to_string()
        } else if let Some(rest) = trimmed
            .strip_prefix("profile ")
            .or_else(|| trimmed.strip_prefix("profile\t"))
        {
            let profile_name = rest.trim();
            if profile_name.is_empty() {
                continue;
            }
            profile_name.to_string()
        } else {
            // Skip `[sso-session ...]`, `[services ...]`, etc.
            continue;
        };

        profiles.push(AwsProfileInfo {
            name,
            region: first_nonempty(&fields, &["region", "sso_region"]),
            sso_start_url: first_nonempty(&fields, &["sso_start_url"]),
            role_arn: first_nonempty(&fields, &["role_arn"]),
        });
    }

    profiles
}

// ---------------------------------------------------------------------------
// Google Cloud (~/.config/gcloud/configurations/config_default + ADC)
// ---------------------------------------------------------------------------

/// Parse Google Cloud CLI `config_default` (INI) and, when Application Default
/// Credentials are present, produce a 1-click BigQuery ADC connection.
pub fn parse_gcloud_config(contents: &str, adc_available: bool) -> CloudDiscoveryResult {
    let sections = parse_ini_or_toml_sections(contents, true);
    let mut result = CloudDiscoveryResult::default();

    let mut project: Option<String> = None;
    let mut account: Option<String> = None;
    let mut location: Option<String> = None;

    for (raw_section, fields) in sections {
        let Some(section) = raw_section else {
            continue;
        };
        if section.eq_ignore_ascii_case("core") {
            project = first_nonempty(&fields, &["project"]);
            account = first_nonempty(&fields, &["account"]);
        } else if section.eq_ignore_ascii_case("compute") && location.is_none() {
            location = first_nonempty(&fields, &["region"]);
        }
    }

    let Some(project) = project else {
        return result;
    };

    let display_name = format!("BigQuery ({project})");
    if !adc_available {
        result.skipped.push(SkippedConnection {
            name: display_name,
            reason: DisplayMessage::new(
                "services.tool_import.skip_reasons.gcloud_adc_missing",
                "Application Default Credentials not found (run `gcloud auth application-default login`)",
            ),
        });
        return result;
    }

    let parsed = ParsedConnectionUrl {
        engine: DatabaseType::BigQuery,
        server: BIGQUERY_HOST.to_string(),
        port: Some(443),
        database: Some(project.clone()),
        username: account,
        password: None,
        encrypt: Some(true),
        warehouse: Some(WarehouseSettings::BigQuery(BigQuerySettings {
            billing_project: project,
            location,
            ..Default::default()
        })),
        warehouse_auth: Some(WarehouseAuth::GoogleDefault { impersonate: None }),
        ..Default::default()
    };

    result.profiles.push(DiscoveredCloudProfile {
        source: CloudProfileSource::GoogleCloud,
        source_path: None,
        connection: ImportedConnection {
            name: display_name,
            parsed,
            group: Some(CloudProfileSource::GoogleCloud.label().to_string()),
            environment: ConnectionEnvironment::Unset,
            read_only: false,
            had_password: false,
            has_ssh_handler: false,
            ssh_tunnel: None,
            entra: false,
            group_color: None,
        },
        notes: Vec::new(),
    });

    result
}

// ---------------------------------------------------------------------------
// dbt (~/.dbt/profiles.yml)
// ---------------------------------------------------------------------------

/// Parse dbt `~/.dbt/profiles.yml` for Snowflake, BigQuery, Databricks, and
/// Redshift targets. Jinja `{{ env_var(...) }}` expressions are handled
/// gracefully without crashing or evaluating arbitrary expressions.
pub fn parse_dbt_profiles_yml(contents: &str) -> CloudDiscoveryResult {
    let mut result = CloudDiscoveryResult::default();
    let targets = parse_dbt_targets(contents);

    for target in targets {
        let display_name = format!("{} ({})", target.profile_name, target.target_name);
        let mut notes = Vec::new();
        let mut saw_env_var = false;

        let mut get_clean = |keys: &[&str]| -> Option<String> {
            for key in keys {
                if let Some(raw) = target.fields.get(*key) {
                    if contains_jinja(raw) {
                        saw_env_var = true;
                        return None;
                    }
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_string());
                    }
                }
            }
            None
        };

        let raw_has_any = |keys: &[&str]| -> bool {
            keys.iter()
                .any(|k| target.fields.get(*k).is_some_and(|v| !v.trim().is_empty()))
        };

        let Some(engine_type) = get_clean(&["type"]).map(|s| s.to_ascii_lowercase()) else {
            continue;
        };

        let env = infer_environment(&target.target_name);
        let group = Some(CloudProfileSource::Dbt.label().to_string());

        match engine_type.as_str() {
            "snowflake" => {
                let Some(account) = get_clean(&["account"]) else {
                    result.skipped.push(SkippedConnection {
                        name: display_name,
                        reason: DisplayMessage::new(
                            "services.tool_import.skip_reasons.no_host",
                            "Snowflake dbt target missing account (or uses env_var)",
                        ),
                    });
                    continue;
                };
                let server = normalize_snowflake_host(&account);
                let username = get_clean(&["user", "username"]);
                let warehouse = get_clean(&["warehouse"]);
                let role = get_clean(&["role"]);
                let database = get_clean(&["database", "dbname"]);
                let schema = get_clean(&["schema"]);
                let query_tag = get_clean(&["query_tag"]);
                let key_path = get_clean(&["private_key_path", "private_key_file"]);
                let authenticator = get_clean(&["authenticator"]).map(|s| s.to_ascii_lowercase());
                let has_passphrase =
                    raw_has_any(&["private_key_passphrase", "private_key_file_pwd"]);
                let has_secret = raw_has_any(&["password", "token"]);

                let (warehouse_auth, had_password) = if let Some(path) = key_path {
                    (
                        Some(WarehouseAuth::SnowflakeKeyPair {
                            username: username.clone().unwrap_or_default(),
                            key_path: expand_tilde(&path),
                            passphrase_ref: SecretRef::empty_in_memory(),
                        }),
                        has_passphrase,
                    )
                } else if authenticator.as_deref() == Some("externalbrowser") {
                    (
                        Some(WarehouseAuth::BrowserOAuth {
                            client_id: String::new(),
                            redirect_port: None,
                            client_secret_ref: SecretRef::empty_in_memory(),
                            impersonate: None,
                        }),
                        false,
                    )
                } else if has_secret {
                    (None, true)
                } else {
                    (
                        Some(WarehouseAuth::BrowserOAuth {
                            client_id: String::new(),
                            redirect_port: None,
                            client_secret_ref: SecretRef::empty_in_memory(),
                            impersonate: None,
                        }),
                        false,
                    )
                };

                if saw_env_var {
                    notes.push(
                        "One or more fields used dbt env_var(...) placeholders and were left blank."
                            .to_string(),
                    );
                }

                result.profiles.push(DiscoveredCloudProfile {
                    source: CloudProfileSource::Dbt,
                    source_path: None,
                    connection: ImportedConnection {
                        name: display_name,
                        parsed: ParsedConnectionUrl {
                            engine: DatabaseType::Snowflake,
                            server,
                            port: Some(443),
                            database,
                            username,
                            password: None,
                            encrypt: Some(true),
                            warehouse: Some(WarehouseSettings::Snowflake(SnowflakeSettings {
                                warehouse,
                                role,
                                schema,
                                query_tag,
                            })),
                            warehouse_auth,
                            ..Default::default()
                        },
                        group,
                        environment: env,
                        read_only: false,
                        had_password,
                        has_ssh_handler: false,
                        ssh_tunnel: None,
                        entra: false,
                        group_color: None,
                    },
                    notes,
                });
            }
            "bigquery" => {
                let project = get_clean(&["project", "execution_project"]);
                let Some(project) = project else {
                    result.skipped.push(SkippedConnection {
                        name: display_name,
                        reason: DisplayMessage::new(
                            "services.tool_import.skip_reasons.no_host",
                            "BigQuery dbt target missing project (or uses env_var)",
                        ),
                    });
                    continue;
                };
                let dataset = get_clean(&["dataset", "schema"]);
                let location = get_clean(&["location"]);
                let keyfile = get_clean(&["keyfile"]);
                let method = get_clean(&["method"]).map(|s| s.to_ascii_lowercase());
                let impersonate = get_clean(&["impersonate_service_account"]);
                let max_bytes = get_clean(&["maximum_bytes_billed"]).and_then(|v| v.parse().ok());

                let warehouse_auth = match method.as_deref() {
                    Some("service-account") => {
                        if let Some(path) = keyfile {
                            Some(WarehouseAuth::GoogleServiceAccountFile {
                                path: expand_tilde(&path),
                                impersonate,
                            })
                        } else {
                            Some(WarehouseAuth::GoogleDefault { impersonate })
                        }
                    }
                    _ => Some(WarehouseAuth::GoogleDefault { impersonate }),
                };

                let mut bq = BigQuerySettings {
                    billing_project: project.clone(),
                    default_dataset: dataset,
                    location,
                    ..Default::default()
                };
                if let Some(cap) = max_bytes {
                    bq.maximum_bytes_billed = Some(cap);
                }

                if saw_env_var {
                    notes.push(
                        "One or more fields used dbt env_var(...) placeholders and were left blank."
                            .to_string(),
                    );
                }

                result.profiles.push(DiscoveredCloudProfile {
                    source: CloudProfileSource::Dbt,
                    source_path: None,
                    connection: ImportedConnection {
                        name: display_name,
                        parsed: ParsedConnectionUrl {
                            engine: DatabaseType::BigQuery,
                            server: BIGQUERY_HOST.to_string(),
                            port: Some(443),
                            database: Some(project),
                            username: None,
                            password: None,
                            encrypt: Some(true),
                            warehouse: Some(WarehouseSettings::BigQuery(bq)),
                            warehouse_auth,
                            ..Default::default()
                        },
                        group,
                        environment: env,
                        read_only: false,
                        had_password: false,
                        has_ssh_handler: false,
                        ssh_tunnel: None,
                        entra: false,
                        group_color: None,
                    },
                    notes,
                });
            }
            "databricks" => {
                let Some(raw_host) = get_clean(&["host"]) else {
                    result.skipped.push(SkippedConnection {
                        name: display_name,
                        reason: DisplayMessage::new(
                            "services.tool_import.skip_reasons.no_host",
                            "Databricks dbt target missing host (or uses env_var)",
                        ),
                    });
                    continue;
                };
                let server = strip_url_scheme_and_path(&raw_host);
                let warehouse_id = get_clean(&["warehouse_id"])
                    .or_else(|| {
                        get_clean(&["http_path"]).and_then(|p| extract_databricks_warehouse_id(&p))
                    })
                    .unwrap_or_default();
                let catalog = get_clean(&["catalog"]);
                let schema = get_clean(&["schema"]);
                let auth_type = get_clean(&["auth_type"]).map(|s| s.to_ascii_lowercase());
                let client_id = get_clean(&["client_id"]);
                // Check raw presence for token so env_var('DATABRICKS_TOKEN') still
                // marks `had_password = true` and records the note.
                let has_token = raw_has_any(&["token"]);
                if target
                    .fields
                    .get("token")
                    .is_some_and(|raw| contains_jinja(raw))
                {
                    saw_env_var = true;
                }
                let has_client_secret = raw_has_any(&["client_secret"]);

                let (warehouse_auth, had_password) = match auth_type.as_deref() {
                    Some("oauth") if client_id.is_some() => (
                        Some(WarehouseAuth::ClientCredentials {
                            client_id: client_id.unwrap_or_default(),
                            secret_ref: SecretRef::empty_in_memory(),
                        }),
                        has_client_secret,
                    ),
                    Some("oauth") => (
                        Some(WarehouseAuth::BrowserOAuth {
                            client_id: String::new(),
                            redirect_port: None,
                            client_secret_ref: SecretRef::empty_in_memory(),
                            impersonate: None,
                        }),
                        false,
                    ),
                    _ => (None, has_token),
                };

                if saw_env_var {
                    notes.push(
                        "One or more fields used dbt env_var(...) placeholders and were left blank."
                            .to_string(),
                    );
                }

                result.profiles.push(DiscoveredCloudProfile {
                    source: CloudProfileSource::Dbt,
                    source_path: None,
                    connection: ImportedConnection {
                        name: display_name,
                        parsed: ParsedConnectionUrl {
                            engine: DatabaseType::Databricks,
                            server,
                            port: Some(443),
                            database: catalog,
                            username: None,
                            password: None,
                            encrypt: Some(true),
                            warehouse: Some(WarehouseSettings::Databricks(DatabricksSettings {
                                warehouse_id,
                                schema,
                                start_without_asking: false,
                            })),
                            warehouse_auth,
                            ..Default::default()
                        },
                        group,
                        environment: env,
                        read_only: false,
                        had_password,
                        has_ssh_handler: false,
                        ssh_tunnel: None,
                        entra: false,
                        group_color: None,
                    },
                    notes,
                });
            }
            "redshift" => {
                let Some(host) = get_clean(&["host"]) else {
                    result.skipped.push(SkippedConnection {
                        name: display_name,
                        reason: DisplayMessage::new(
                            "services.tool_import.skip_reasons.no_host",
                            "Redshift dbt target missing host (or uses env_var)",
                        ),
                    });
                    continue;
                };
                let port = get_clean(&["port"])
                    .and_then(|p| p.parse::<u16>().ok())
                    .or(Some(5439));
                let dbname = get_clean(&["dbname", "database"]);
                let user = get_clean(&["user", "username"]);
                let cluster_id = get_clean(&["cluster_id"]);
                let workgroup = get_clean(&["workgroup", "workgroup_name"]);
                let region = get_clean(&["region"]);
                let method = get_clean(&["method"]).map(|s| s.to_ascii_lowercase());
                let iam_profile = get_clean(&["iam_profile", "aws_profile"]);
                let has_password = raw_has_any(&["password", "pass"]);
                if target
                    .fields
                    .get("password")
                    .or_else(|| target.fields.get("pass"))
                    .is_some_and(|raw| contains_jinja(raw))
                {
                    saw_env_var = true;
                }

                let deployment = if let Some(cluster_id) = cluster_id {
                    RedshiftDeployment::Provisioned { cluster_id }
                } else if let Some(workgroup) = workgroup {
                    RedshiftDeployment::Serverless { workgroup }
                } else {
                    RedshiftDeployment::Detect
                };

                let (warehouse_auth, had_password) = if method.as_deref() == Some("iam") {
                    (
                        Some(WarehouseAuth::RedshiftIam {
                            profile: iam_profile,
                            db_user: user.clone().unwrap_or_default(),
                        }),
                        false,
                    )
                } else {
                    (None, has_password)
                };

                if saw_env_var {
                    notes.push(
                        "One or more fields used dbt env_var(...) placeholders and were left blank."
                            .to_string(),
                    );
                }

                result.profiles.push(DiscoveredCloudProfile {
                    source: CloudProfileSource::Dbt,
                    source_path: None,
                    connection: ImportedConnection {
                        name: display_name,
                        parsed: ParsedConnectionUrl {
                            engine: DatabaseType::Redshift,
                            server: host,
                            port,
                            database: dbname,
                            username: user,
                            password: None,
                            encrypt: Some(true),
                            warehouse: Some(WarehouseSettings::Redshift(RedshiftSettings {
                                deployment,
                                region,
                            })),
                            warehouse_auth,
                            ..Default::default()
                        },
                        group,
                        environment: env,
                        read_only: false,
                        had_password,
                        has_ssh_handler: false,
                        ssh_tunnel: None,
                        entra: false,
                        group_color: None,
                    },
                    notes,
                });
            }
            other => {
                result.skipped.push(SkippedConnection {
                    name: display_name,
                    reason: DisplayMessage::new(
                        "services.tool_import.skip_reasons.engine_unsupported",
                        format!("dbt target type '{other}' is not a cloud warehouse"),
                    )
                    .with_arg("engine_name", other),
                });
            }
        }
    }

    result
}

// ---------------------------------------------------------------------------
// Shared lightweight parsers (INI / TOML and dbt YAML)
// ---------------------------------------------------------------------------

struct DbtTarget {
    profile_name: String,
    target_name: String,
    fields: BTreeMap<String, String>,
}

/// Indentation-based YAML subset parser tailored to dbt's `profiles.yml`:
///
/// ```yaml
/// <profile_name>:
///   target: dev
///   outputs:
///     <target_name>:
///       type: snowflake
///       account: ...
/// ```
fn parse_dbt_targets(contents: &str) -> Vec<DbtTarget> {
    let mut targets = Vec::new();

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum State {
        TopLevel,
        InProfile {
            profile_indent: usize,
        },
        InOutputs {
            profile_indent: usize,
            outputs_indent: usize,
        },
        InTarget {
            profile_indent: usize,
            outputs_indent: usize,
            target_indent: usize,
        },
        InNestedBlock {
            profile_indent: usize,
            outputs_indent: usize,
            target_indent: usize,
            nested_indent: usize,
        },
    }

    let mut state = State::TopLevel;
    let mut current_profile = String::new();
    let mut current_target_name = String::new();
    let mut current_fields: BTreeMap<String, String> = BTreeMap::new();

    let flush_target = |targets: &mut Vec<DbtTarget>,
                        profile: &str,
                        target_name: &mut String,
                        fields: &mut BTreeMap<String, String>| {
        if !target_name.is_empty() && !fields.is_empty() {
            targets.push(DbtTarget {
                profile_name: profile.to_string(),
                target_name: std::mem::take(target_name),
                fields: std::mem::take(fields),
            });
        } else {
            target_name.clear();
            fields.clear();
        }
    };

    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches('\r');
        let stripped = strip_yaml_comment(line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
            continue;
        }
        let indent = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();

        // Exit nested blocks when indentation drops back.
        loop {
            match state {
                State::InNestedBlock {
                    profile_indent,
                    outputs_indent,
                    target_indent,
                    nested_indent,
                } if indent <= nested_indent => {
                    state = State::InTarget {
                        profile_indent,
                        outputs_indent,
                        target_indent,
                    };
                }
                State::InTarget {
                    profile_indent,
                    outputs_indent,
                    target_indent,
                } if indent <= target_indent => {
                    flush_target(
                        &mut targets,
                        &current_profile,
                        &mut current_target_name,
                        &mut current_fields,
                    );
                    state = State::InOutputs {
                        profile_indent,
                        outputs_indent,
                    };
                }
                State::InOutputs {
                    profile_indent,
                    outputs_indent,
                } if indent <= outputs_indent => {
                    state = State::InProfile { profile_indent };
                }
                State::InProfile { profile_indent } if indent <= profile_indent => {
                    state = State::TopLevel;
                }
                _ => break,
            }
        }

        // Ignore list items inside nested blocks.
        if trimmed.starts_with('-') {
            continue;
        }

        let Some((raw_key, raw_val)) = split_yaml_key_value(trimmed) else {
            continue;
        };
        let key = unquote_scalar(raw_key);
        let val = unquote_scalar(raw_val);

        match state {
            State::TopLevel => {
                if key.eq_ignore_ascii_case("config") || key.starts_with('.') {
                    continue;
                }
                current_profile = key;
                state = State::InProfile {
                    profile_indent: indent,
                };
            }
            State::InProfile { profile_indent } => {
                if key.eq_ignore_ascii_case("outputs") {
                    state = State::InOutputs {
                        profile_indent,
                        outputs_indent: indent,
                    };
                }
            }
            State::InOutputs {
                profile_indent,
                outputs_indent,
            } => {
                current_target_name = key;
                current_fields.clear();
                state = State::InTarget {
                    profile_indent,
                    outputs_indent,
                    target_indent: indent,
                };
            }
            State::InTarget {
                profile_indent,
                outputs_indent,
                target_indent,
            } => {
                if key == "<<" {
                    continue;
                }
                if val.is_empty() {
                    // Start of a nested mapping or sequence under a target (e.g. `keyfile_json:`).
                    state = State::InNestedBlock {
                        profile_indent,
                        outputs_indent,
                        target_indent,
                        nested_indent: indent,
                    };
                } else {
                    current_fields.insert(key.to_ascii_lowercase(), val);
                }
            }
            State::InNestedBlock { .. } => {
                // Skip nested structures cleanly.
            }
        }
    }

    flush_target(
        &mut targets,
        &current_profile,
        &mut current_target_name,
        &mut current_fields,
    );

    targets
}

fn split_yaml_key_value(trimmed: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in trimmed.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            ':' if !in_single && !in_double => {
                let rest = &trimmed[idx + 1..];
                if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                    return Some((trimmed[..idx].trim(), rest.trim()));
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_ws = true;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            prev_ws = false;
            continue;
        }
        match ch {
            '\\' if in_double => {
                escaped = true;
                prev_ws = false;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                prev_ws = false;
            }
            '"' if !in_single => {
                in_double = !in_double;
                prev_ws = false;
            }
            '#' if !in_single && !in_double && prev_ws => return &line[..idx],
            c => prev_ws = c.is_whitespace(),
        }
    }
    line
}

/// Parse an INI or simple TOML document into ordered `(Option<section_name>, key -> value)` pairs.
/// Keys are lowercased. Inline `#` comments (and `;` comments when `allow_semicolon_comments`
/// is true) outside quotes are stripped.
fn parse_ini_or_toml_sections(
    contents: &str,
    allow_semicolon_comments: bool,
) -> Vec<(Option<String>, BTreeMap<String, String>)> {
    let mut sections: Vec<(Option<String>, BTreeMap<String, String>)> = Vec::new();
    let mut current_name: Option<String> = None;
    let mut current_map: BTreeMap<String, String> = BTreeMap::new();

    for raw_line in contents.lines() {
        let line = raw_line.trim_end_matches('\r');
        let cleaned = strip_ini_comment(line, allow_semicolon_comments).trim();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.starts_with('[') && cleaned.ends_with(']') && !cleaned.starts_with("[[") {
            if current_name.is_some() || !current_map.is_empty() {
                sections.push((current_name.take(), std::mem::take(&mut current_map)));
            }
            let header = cleaned[1..cleaned.len() - 1].trim();
            let header = unquote_scalar(header);
            current_name = Some(header);
            continue;
        }
        if let Some((raw_key, raw_val)) = cleaned.split_once('=') {
            let key = unquote_scalar(raw_key.trim()).to_ascii_lowercase();
            let val = unquote_scalar(raw_val.trim());
            if !key.is_empty() {
                current_map.insert(key, val);
            }
        }
    }

    if current_name.is_some() || !current_map.is_empty() {
        sections.push((current_name, current_map));
    }

    sections
}

fn strip_ini_comment(line: &str, allow_semicolon: bool) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            ';' if allow_semicolon && !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        let inner = &trimmed[1..trimmed.len() - 1];
        if trimmed.starts_with('"') {
            return inner
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
                .to_string();
        }
        return inner.replace("''", "'");
    }
    trimmed.to_string()
}

fn contains_jinja(value: &str) -> bool {
    value.contains("{{") && value.contains("}}")
}

fn first_nonempty(fields: &BTreeMap<String, String>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = fields.get(*key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn strip_url_scheme_and_path(raw: &str) -> String {
    let s = raw.trim();
    let without_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("HTTPS://"))
        .or_else(|| s.strip_prefix("HTTP://"))
        .unwrap_or(s);
    without_scheme
        .split('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

fn infer_environment(name: &str) -> ConnectionEnvironment {
    let lower = name.to_ascii_lowercase();
    if lower == "prod"
        || lower == "production"
        || lower.ends_with("_prod")
        || lower.ends_with("-prod")
    {
        ConnectionEnvironment::Production
    } else if lower == "staging" || lower == "stage" || lower.ends_with("_staging") {
        ConnectionEnvironment::Staging
    } else if lower == "dev" || lower == "development" || lower.ends_with("_dev") {
        ConnectionEnvironment::Dev
    } else if lower == "test" || lower == "qa" {
        ConnectionEnvironment::Test
    } else if lower == "local" {
        ConnectionEnvironment::Local
    } else {
        ConnectionEnvironment::Unset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_store::ExportedAuthentication;
    use crate::tool_import::preview_to_bundle;
    use std::collections::HashSet;

    #[test]
    fn snowflake_cli_toml_parses_oauth_keypair_and_pat() {
        let toml = r#"
default_connection_name = "analytics"

[cli.logs]
level = "info"

[analytics]
account = "orgname-acct123"
user = "alice"
warehouse = "COMPUTE_WH"
role = "ANALYST"
database = "ANALYTICS_DB"
schema = "PUBLIC"
authenticator = "externalbrowser"

[svc_keypair]
account = "orgname-prod.snowflakecomputing.com"
user = "svc_dbt"
private_key_file = "/opt/keys/rsa_key.p8"
private_key_file_pwd = "super-secret-passphrase"
warehouse = "ETL_WH"

[pat_profile]
account = "orgname-dev"
user = "bob"
token = "ver_1_super_secret_pat_value"
database = "DEV_DB"
"#;

        let res = parse_snowflake_connections_toml(toml);
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        assert_eq!(res.profiles.len(), 3);

        // 1. Browser OAuth
        let p0 = &res.profiles[0];
        assert_eq!(p0.source, CloudProfileSource::SnowflakeCli);
        assert_eq!(p0.connection.name, "Snowflake (analytics)");
        assert_eq!(
            p0.connection.parsed.server,
            "orgname-acct123.snowflakecomputing.com"
        );
        assert_eq!(
            p0.connection.parsed.database.as_deref(),
            Some("ANALYTICS_DB")
        );
        assert_eq!(p0.connection.parsed.username.as_deref(), Some("alice"));
        assert!(!p0.connection.had_password);
        assert!(matches!(
            p0.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::BrowserOAuth { .. })
        ));
        assert_eq!(
            p0.connection.parsed.warehouse,
            Some(WarehouseSettings::Snowflake(SnowflakeSettings {
                warehouse: Some("COMPUTE_WH".into()),
                role: Some("ANALYST".into()),
                schema: Some("PUBLIC".into()),
                query_tag: None,
            }))
        );

        // 2. Key-pair (passphrase must NOT be stored)
        let p1 = &res.profiles[1];
        assert_eq!(
            p1.connection.parsed.server,
            "orgname-prod.snowflakecomputing.com"
        );
        assert!(p1.connection.had_password);
        assert_eq!(p1.connection.parsed.password, None);
        match &p1.connection.parsed.warehouse_auth {
            Some(WarehouseAuth::SnowflakeKeyPair {
                username,
                key_path,
                passphrase_ref,
            }) => {
                assert_eq!(username, "svc_dbt");
                assert_eq!(key_path, &PathBuf::from("/opt/keys/rsa_key.p8"));
                assert_eq!(passphrase_ref, &SecretRef::empty_in_memory());
            }
            other => panic!("expected SnowflakeKeyPair, got {other:?}"),
        }

        // 3. PAT -> AuthToken in bundle, secret never persisted
        let p2 = &res.profiles[2];
        assert!(p2.connection.had_password);
        assert_eq!(p2.connection.parsed.password, None);
        assert!(p2.connection.parsed.warehouse_auth.is_none());

        let (bundle, skipped) = preview_to_bundle(&res.to_import_preview(), &HashSet::new());
        assert!(skipped.is_empty());
        let pat_exported = bundle
            .profiles
            .iter()
            .find(|p| p.name == "Snowflake (pat_profile)")
            .unwrap();
        assert!(matches!(
            pat_exported.authentication,
            ExportedAuthentication::AuthToken
        ));
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(!json.contains("super-secret-passphrase"));
        assert!(!json.contains("ver_1_super_secret_pat_value"));
    }

    #[test]
    fn snowsql_config_inherits_defaults_and_strips_passwords() {
        let ini = "[connections]\r\naccountname = myorg-main\r\nusername = jdoe\r\nwarehousename = WH_DEFAULT\r\npassword = top-secret-pw\r\n\r\n[connections.prod]\r\naccountname = myorg-prod\r\nauthenticator = externalbrowser\r\nrolename = SYSADMIN\r\n";

        let res = parse_snowsql_config(ini);
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        assert_eq!(res.profiles.len(), 2);

        let default_p = &res.profiles[0];
        assert_eq!(default_p.connection.name, "SnowSQL (default)");
        assert_eq!(
            default_p.connection.parsed.server,
            "myorg-main.snowflakecomputing.com"
        );
        assert!(default_p.connection.had_password);
        assert_eq!(default_p.connection.parsed.password, None);

        let prod_p = &res.profiles[1];
        assert_eq!(prod_p.connection.name, "SnowSQL (prod)");
        assert_eq!(
            prod_p.connection.environment,
            ConnectionEnvironment::Production
        );
        assert_eq!(prod_p.connection.parsed.username.as_deref(), Some("jdoe"));
        assert!(matches!(
            prod_p.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::BrowserOAuth { .. })
        ));
        let Some(WarehouseSettings::Snowflake(sf)) = &prod_p.connection.parsed.warehouse else {
            panic!("expected Snowflake settings");
        };
        assert_eq!(sf.warehouse.as_deref(), Some("WH_DEFAULT"));
        assert_eq!(sf.role.as_deref(), Some("SYSADMIN"));
    }

    #[test]
    fn dbt_profiles_yml_parses_all_four_cloud_warehouses_and_env_vars() {
        let yml = r#"
jaffle_shop:
  target: dev
  outputs:
    dev:
      type: snowflake
      account: xy12345.us-east-1
      user: dbt_user
      role: TRANSFORMER
      database: ANALYTICS
      warehouse: TRANSFORMING
      schema: DBT_DEV
      private_key_path: /keys/snowflake.p8
    bq_oauth:
      type: bigquery
      method: oauth
      project: my-gcp-project
      dataset: analytics
      location: US
    bq_sa:
      type: bigquery
      method: service-account
      project: my-gcp-prod
      dataset: core
      keyfile: /keys/bq-sa.json
      location: EU
    dbx_prod:
      type: databricks
      catalog: main
      schema: gold
      host: https://adb-123456.7.azuredatabricks.net
      http_path: /sql/1.0/warehouses/abc123def456
      token: "{{ env_var('DATABRICKS_TOKEN') }}"
    rs_iam:
      type: redshift
      method: iam
      cluster_id: analytics-cluster
      region: us-east-1
      host: analytics-cluster.abc.us-east-1.redshift.amazonaws.com
      port: 5439
      dbname: analytics
      user: dbt_iam
      iam_profile: data-prod
    rs_pw:
      type: redshift
      host: legacy.abc.us-west-2.redshift.amazonaws.com
      port: 5439
      dbname: legacy
      user: admin
      password: "{{ env_var('REDSHIFT_PW') }}"
    local_pg:
      type: postgres
      host: localhost
      dbname: dev
"#;

        let res = parse_dbt_profiles_yml(yml);
        assert_eq!(res.profiles.len(), 6, "{:?}", res.profiles);
        assert_eq!(res.skipped.len(), 1);
        assert_eq!(res.skipped[0].name, "jaffle_shop (local_pg)");

        // Snowflake
        let sf = &res.profiles[0];
        assert_eq!(sf.connection.parsed.engine, DatabaseType::Snowflake);
        assert_eq!(
            sf.connection.parsed.server,
            "xy12345.us-east-1.snowflakecomputing.com"
        );
        assert_eq!(sf.connection.environment, ConnectionEnvironment::Dev);
        assert!(matches!(
            sf.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::SnowflakeKeyPair { .. })
        ));

        // BigQuery OAuth
        let bq_oauth = &res.profiles[1];
        assert_eq!(bq_oauth.connection.parsed.engine, DatabaseType::BigQuery);
        assert_eq!(bq_oauth.connection.parsed.server, BIGQUERY_HOST);
        assert!(matches!(
            bq_oauth.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::GoogleDefault { .. })
        ));
        let Some(WarehouseSettings::BigQuery(bq_set)) = &bq_oauth.connection.parsed.warehouse
        else {
            panic!("expected BigQuerySettings");
        };
        assert_eq!(bq_set.billing_project, "my-gcp-project");
        assert_eq!(bq_set.default_dataset.as_deref(), Some("analytics"));
        assert_eq!(bq_set.location.as_deref(), Some("US"));

        // BigQuery service-account
        let bq_sa = &res.profiles[2];
        match &bq_sa.connection.parsed.warehouse_auth {
            Some(WarehouseAuth::GoogleServiceAccountFile { path, .. }) => {
                assert_eq!(path, &PathBuf::from("/keys/bq-sa.json"));
            }
            other => panic!("expected GoogleServiceAccountFile, got {other:?}"),
        }

        // Databricks with env_var token
        let dbx = &res.profiles[3];
        assert_eq!(dbx.connection.parsed.engine, DatabaseType::Databricks);
        assert_eq!(
            dbx.connection.parsed.server,
            "adb-123456.7.azuredatabricks.net"
        );
        assert_eq!(dbx.connection.parsed.database.as_deref(), Some("main"));
        assert_eq!(
            dbx.connection.environment,
            ConnectionEnvironment::Production
        );
        assert!(dbx.connection.had_password);
        assert_eq!(dbx.connection.parsed.password, None);
        assert!(!dbx.notes.is_empty());
        let Some(WarehouseSettings::Databricks(dbx_set)) = &dbx.connection.parsed.warehouse else {
            panic!("expected DatabricksSettings");
        };
        assert_eq!(dbx_set.warehouse_id, "abc123def456");
        assert_eq!(dbx_set.schema.as_deref(), Some("gold"));

        // Redshift IAM
        let rs_iam = &res.profiles[4];
        assert_eq!(rs_iam.connection.parsed.engine, DatabaseType::Redshift);
        assert_eq!(rs_iam.connection.parsed.port, Some(5439));
        assert_eq!(
            rs_iam.connection.parsed.database.as_deref(),
            Some("analytics")
        );
        assert_eq!(
            rs_iam.connection.parsed.warehouse,
            Some(WarehouseSettings::Redshift(RedshiftSettings {
                deployment: RedshiftDeployment::Provisioned {
                    cluster_id: "analytics-cluster".into(),
                },
                region: Some("us-east-1".into()),
            }))
        );
        assert_eq!(
            rs_iam.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::RedshiftIam {
                profile: Some("data-prod".into()),
                db_user: "dbt_iam".into(),
            })
        );

        // Redshift password
        let rs_pw = &res.profiles[5];
        assert_eq!(rs_pw.connection.parsed.engine, DatabaseType::Redshift);
        assert!(rs_pw.connection.parsed.warehouse_auth.is_none());
        assert!(rs_pw.connection.had_password);
        assert_eq!(rs_pw.connection.parsed.password, None);
        assert!(!rs_pw.notes.is_empty());
    }

    #[test]
    fn databricks_cfg_parses_pat_oauth_m2m_and_cli_auth() {
        let cfg = r#"
[DEFAULT]
host = https://adb-111.1.azuredatabricks.net/
token = dapi_secret_token_123
warehouse_id = wh_default_1

[prod]
host = https://dbc-222.cloud.databricks.com
auth_type = oauth-m2m
client_id = sp-client-id-42
client_secret = sp-super-secret
http_path = /sql/1.0/warehouses/wh_prod_99

[dev]
host = https://dbc-333.cloud.databricks.com
auth_type = databricks-cli
http_path = /sql/1.0/endpoints/ep_dev_7
"#;

        let res = parse_databricks_cfg(cfg);
        assert!(res.skipped.is_empty());
        assert_eq!(res.profiles.len(), 3);

        let p0 = &res.profiles[0];
        assert_eq!(p0.connection.name, "Databricks (DEFAULT)");
        assert_eq!(p0.connection.parsed.server, "adb-111.1.azuredatabricks.net");
        assert!(p0.connection.had_password);
        assert_eq!(p0.connection.parsed.password, None);
        assert!(p0.connection.parsed.warehouse_auth.is_none());

        let p1 = &res.profiles[1];
        assert_eq!(p1.connection.environment, ConnectionEnvironment::Production);
        assert!(p1.connection.had_password);
        assert_eq!(
            p1.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::ClientCredentials {
                client_id: "sp-client-id-42".into(),
                secret_ref: SecretRef::empty_in_memory(),
            })
        );
        let Some(WarehouseSettings::Databricks(s1)) = &p1.connection.parsed.warehouse else {
            panic!("expected DatabricksSettings");
        };
        assert_eq!(s1.warehouse_id, "wh_prod_99");

        let p2 = &res.profiles[2];
        assert_eq!(p2.connection.environment, ConnectionEnvironment::Dev);
        assert!(matches!(
            p2.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::BrowserOAuth { .. })
        ));
        let Some(WarehouseSettings::Databricks(s2)) = &p2.connection.parsed.warehouse else {
            panic!("expected DatabricksSettings");
        };
        assert_eq!(s2.warehouse_id, "ep_dev_7");

        let (bundle, _) = preview_to_bundle(&res.to_import_preview(), &HashSet::new());
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(!json.contains("dapi_secret_token_123"));
        assert!(!json.contains("sp-super-secret"));
    }

    #[test]
    fn aws_config_lists_default_and_named_profiles_only() {
        let cfg = r#"
[default]
region = us-east-1
output = json

[profile analytics-prod]
region = us-west-2
sso_start_url = https://acme.awsapps.com/start
sso_role_name = DataAnalyst

[profile redshift-admin]
region = eu-west-1
role_arn = arn:aws:iam::123456789012:role/RedshiftAdmin

[sso-session corp]
sso_start_url = https://acme.awsapps.com/start
sso_region = us-east-1
"#;

        let profiles = list_aws_profiles_from_str(cfg);
        assert_eq!(profiles.len(), 3);
        assert_eq!(
            profiles[0],
            AwsProfileInfo {
                name: "default".into(),
                region: Some("us-east-1".into()),
                sso_start_url: None,
                role_arn: None,
            }
        );
        assert_eq!(
            profiles[1],
            AwsProfileInfo {
                name: "analytics-prod".into(),
                region: Some("us-west-2".into()),
                sso_start_url: Some("https://acme.awsapps.com/start".into()),
                role_arn: None,
            }
        );
        assert_eq!(
            profiles[2],
            AwsProfileInfo {
                name: "redshift-admin".into(),
                region: Some("eu-west-1".into()),
                sso_start_url: None,
                role_arn: Some("arn:aws:iam::123456789012:role/RedshiftAdmin".into()),
            }
        );
    }

    #[test]
    fn gcloud_config_offers_bigquery_adc_only_when_adc_present() {
        let cfg = r#"
[core]
account = alice@example.com
project = my-analytics-prod

[compute]
region = us-central1
"#;

        let with_adc = parse_gcloud_config(cfg, true);
        assert!(with_adc.skipped.is_empty());
        assert_eq!(with_adc.profiles.len(), 1);
        let p = &with_adc.profiles[0];
        assert_eq!(p.connection.name, "BigQuery (my-analytics-prod)");
        assert_eq!(p.connection.parsed.engine, DatabaseType::BigQuery);
        assert_eq!(p.connection.parsed.server, BIGQUERY_HOST);
        assert_eq!(
            p.connection.parsed.database.as_deref(),
            Some("my-analytics-prod")
        );
        assert_eq!(
            p.connection.parsed.username.as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            p.connection.parsed.warehouse_auth,
            Some(WarehouseAuth::GoogleDefault { impersonate: None })
        );

        let without_adc = parse_gcloud_config(cfg, false);
        assert!(without_adc.profiles.is_empty());
        assert_eq!(without_adc.skipped.len(), 1);
    }

    #[test]
    fn discover_from_home_reads_all_local_sources_without_leaking_secrets() {
        let dir = std::env::temp_dir().join(format!(
            "sqlly-cloud-discovery-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join(".snowflake")).unwrap();
        std::fs::create_dir_all(dir.join(".dbt")).unwrap();
        std::fs::create_dir_all(dir.join(".aws")).unwrap();
        std::fs::create_dir_all(dir.join(".config/gcloud/configurations")).unwrap();

        std::fs::write(
            dir.join(".snowflake/connections.toml"),
            "[main]\naccount = \"acme-prod\"\ntoken = \"sf_secret_pat\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".databrickscfg"),
            "[DEFAULT]\nhost = https://dbc-1.cloud.databricks.com\ntoken = dbx_secret_pat\nwarehouse_id = w1\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".aws/config"),
            "[default]\nregion = us-east-1\n[profile rs]\nregion = us-west-2\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".config/gcloud/configurations/config_default"),
            "[core]\nproject = gcp-proj-1\n",
        )
        .unwrap();
        std::fs::write(
            dir.join(".config/gcloud/application_default_credentials.json"),
            "{}",
        )
        .unwrap();

        let res = discover_local_cloud_profiles_from_home(&dir);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(res.profiles.len(), 3);
        assert_eq!(res.aws_profiles.len(), 2);
        let preview = res.into_import_preview();
        let (bundle, skipped) = preview_to_bundle(&preview, &HashSet::new());
        assert!(skipped.is_empty());
        assert_eq!(bundle.profiles.len(), 3);
        let json = serde_json::to_string(&bundle).unwrap();
        assert!(!json.contains("sf_secret_pat"));
        assert!(!json.contains("dbx_secret_pat"));
    }
}

use crate::agent::CliError;
use serde::Deserialize;
use sqlly_core::{AuthenticationType, ConnectionEnvironment, ConnectionProfile, DatabaseType};
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
pub struct StoreFile {
    #[allow(dead_code)]
    pub version: u32,
    #[serde(default)]
    pub profiles: Vec<ConnectionProfile>,
    #[serde(default)]
    pub environments: Vec<EnvironmentRow>,
    #[serde(default)]
    pub clients: Vec<GroupRow>,
    #[serde(default)]
    pub projects: Vec<GroupRow>,
    #[serde(default)]
    pub tunnel_profiles: Vec<sqlly_core::TunnelProfile>,
}

/// A client or project, which hands its safety settings to its connections.
#[derive(Debug, Deserialize)]
pub struct GroupRow {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub safety: serde_json::Value,
}

#[derive(Debug, Deserialize)]
pub struct EnvironmentRow {
    #[allow(dead_code)]
    pub id: uuid::Uuid,
    pub name: String,
    #[serde(default)]
    pub safety: serde_json::Value,
}

pub fn store_path() -> PathBuf {
    if let Ok(path) = std::env::var("SQLLY_CONNECTIONS_FILE")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join("connections.json")
}

/// Lets everything that connects look up saved tunnels in the app's store. It
/// is read again each time: `mcp` runs on while the app edits its tunnels.
pub fn install_tunnel_resolver() {
    sqlly_core::saved_tunnel::install_tunnel_resolver(std::sync::Arc::new(|id| {
        let store = load_saved_store(&store_path())
            .map_err(|_| sqlly_core::saved_tunnel::unreadable_tunnel())?;
        Ok(store.tunnel_profiles.into_iter().find(|t| t.id == id))
    }));
}

/// The saved store plus the provisioned connections (a provisioning file or
/// `SQLLY_CONNECTION_*` variables; see `sqlly_core::provisioning`).
pub fn load_store(path: &Path) -> Result<StoreFile, CliError> {
    let mut store = load_saved_store(path)?;
    let provisioning =
        sqlly_core::provisioning::load_provisioned_connections(dirs::config_dir().map(|dir| {
            dir.join("SQLLY")
                .join(sqlly_core::provisioning::PROVISIONED_FILE_NAME)
        }));
    for warning in &provisioning.warnings {
        eprintln!("warning: provisioned connections: {warning}");
    }
    for profile in provisioning.profiles() {
        if !store.profiles.iter().any(|p| p.id == profile.id) {
            store.profiles.push(profile);
        }
    }
    Ok(store)
}

fn load_saved_store(path: &Path) -> Result<StoreFile, CliError> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|err| {
            CliError::io(format!("failed to parse connections file: {err}"))
                .with_hint("open the app once to create the store")
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: Vec::new(),
            environments: Vec::new(),
            clients: Vec::new(),
            projects: Vec::new(),
        }),
        Err(err) => Err(CliError::io(err.to_string())),
    }
}

/// The connection a command opens. One that goes through a relay is refused:
/// the relay session lives in the app, and opened from here the address would
/// be another server, or another file.
pub fn resolve_connection(
    store: &StoreFile,
    name_or_id: &str,
) -> Result<ConnectionProfile, CliError> {
    let profile = find_connection(store, name_or_id)?;
    if matches!(profile.route, sqlly_core::ConnectionRoute::ViaRelay { .. }) {
        return Err(CliError::usage(format!(
            "connection '{}' goes through a relay, which sqlly-cli cannot use",
            profile.name
        ))
        .with_hint("open it in the app, or choose a connection that is direct or uses a tunnel"));
    }
    Ok(profile)
}

/// Looks a connection up by id or name, without the intent to open it.
pub fn find_connection(store: &StoreFile, name_or_id: &str) -> Result<ConnectionProfile, CliError> {
    if let Ok(id) = uuid::Uuid::parse_str(name_or_id)
        && let Some(profile) = store.profiles.iter().find(|p| p.id.0 == id)
    {
        return Ok(profile.clone());
    }

    let exact: Vec<_> = store
        .profiles
        .iter()
        .filter(|p| p.name == name_or_id)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if exact.len() > 1 {
        return Err(CliError::usage(format!(
            "ambiguous connection '{name_or_id}': multiple profiles share that name"
        )));
    }

    let lower = name_or_id.to_ascii_lowercase();
    let ci: Vec<_> = store
        .profiles
        .iter()
        .filter(|p| p.name.to_ascii_lowercase() == lower)
        .collect();
    match ci.len() {
        0 => Err(
            CliError::not_found(format!("connection not found: {name_or_id}"))
                .with_hint("run: sqlly-cli connections list"),
        ),
        1 => Ok(ci[0].clone()),
        _ => {
            let names: Vec<_> = ci.iter().map(|p| p.name.as_str()).collect();
            Err(CliError::usage(format!(
                "ambiguous connection '{name_or_id}': matches {}",
                names.join(", ")
            )))
        }
    }
}

/// Returns true when the profile targets a production environment.
///
/// Replace with `sqlly_intel::query::safety::production::ProductionGuard` once plan 149 lands.
pub fn is_production(store: &StoreFile, profile: &ConnectionProfile) -> bool {
    if profile.environment == ConnectionEnvironment::Production {
        return true;
    }

    store.environments.iter().any(|env| {
        env.name.eq_ignore_ascii_case("production")
            && env
                .safety
                .get("is_production")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
    })
}

/// Whether a connection is production, and whether it only allows SELECT,
/// counting what its client, project and environment hand down. Never looser
/// than [`is_production`].
pub fn inherited_safety(store: &StoreFile, profile: &ConnectionProfile) -> (bool, bool) {
    let flag = |safety: &serde_json::Value, name: &str| {
        safety
            .get(name)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    let of_group = |rows: &[GroupRow], name: &Option<String>| {
        let name = name.as_deref().map(str::trim).unwrap_or_default();
        rows.iter()
            .filter(|row| !name.is_empty() && row.name.eq_ignore_ascii_case(name))
            .fold((false, false), |(production, select_only), row| {
                (
                    production || flag(&row.safety, "is_production"),
                    select_only || flag(&row.safety, "only_allow_select"),
                )
            })
    };
    let client = of_group(&store.clients, &profile.client);
    let project = of_group(&store.projects, &profile.project);
    let environment = profile
        .environment
        .find_entity(&store.environments, |row| &row.name)
        .map(|row| {
            (
                flag(&row.safety, "is_production"),
                flag(&row.safety, "only_allow_select"),
            )
        })
        .unwrap_or_default();
    let handed_down = client.0 || project.0 || environment.0;
    (
        is_production(store, profile) || profile.production_override.unwrap_or(handed_down),
        profile.block_all_but_select || client.1 || project.1 || environment.1,
    )
}

/// Whether everything on a connection is rolled back, by its own setting or
/// by its client's, project's or environment's.
pub fn inherited_rollback(store: &StoreFile, profile: &ConnectionProfile) -> bool {
    let flag = |safety: &serde_json::Value| {
        safety
            .get("use_outer_transaction_rollback_scope")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    let group = |rows: &[GroupRow], name: &Option<String>| {
        let name = name.as_deref().map(str::trim).unwrap_or_default();
        rows.iter()
            .any(|row| !name.is_empty() && row.name.eq_ignore_ascii_case(name) && flag(&row.safety))
    };
    profile.auto_wrap_rollback
        || group(&store.clients, &profile.client)
        || group(&store.projects, &profile.project)
        || profile
            .environment
            .find_entity(&store.environments, |row| &row.name)
            .is_some_and(|row| flag(&row.safety))
}

pub fn summary(profile: &ConnectionProfile) -> serde_json::Value {
    serde_json::json!({
        "id": profile.id.0,
        "name": profile.name,
        "engine": engine_label(profile.database_type),
        "server": profile.server,
        "port": profile.port,
        "database": profile.database,
        "environment": profile.environment,
        "auth_provider": auth_provider_label(&profile.authentication),
    })
}

pub fn apply_database_override(
    mut profile: ConnectionProfile,
    database: Option<String>,
) -> ConnectionProfile {
    if let Some(db) = database {
        profile.database = Some(db);
    }
    profile
}

pub fn effective_database(profile: &ConnectionProfile) -> Result<String, CliError> {
    if let Some(db) = profile.database.as_ref().filter(|d| !d.is_empty()) {
        return Ok(db.clone());
    }
    // The file engines (SQLite, DuckDB) hold one database whose schema is
    // `main`; libSQL / Turso is a network engine but serves one SQLite
    // database per endpoint, so its default is the same `main`.
    if matches!(
        profile.database_type,
        DatabaseType::Sqlite | DatabaseType::LibSql | DatabaseType::DuckDb
    ) {
        return Ok("main".to_string());
    }
    // ClickHouse sessions start in the `default` database.
    if profile.database_type == DatabaseType::ClickHouse {
        return Ok("default".to_string());
    }
    // Redis connections open on logical database 0.
    if profile.database_type.is_command_engine() {
        return Ok("0".to_string());
    }
    Err(CliError::usage(
        "connection has no database; pass --database",
    ))
}

fn engine_label(engine: DatabaseType) -> &'static str {
    match engine {
        DatabaseType::SqlServer => "SQL Server",
        DatabaseType::AzureSqlDatabase => "Azure SQL",
        DatabaseType::Postgres => "PostgreSQL",
        DatabaseType::MySql | DatabaseType::MariaDb => "MySQL/MariaDB",
        DatabaseType::Sqlite => "SQLite",
        other => other.display_name(),
    }
}

fn auth_provider_label(auth: &AuthenticationType) -> &'static str {
    match auth {
        AuthenticationType::SqlLogin { .. } => "sql",
        AuthenticationType::Integrated => "integrated",
        AuthenticationType::EntraDeviceCode => "entra-device-code",
        AuthenticationType::EntraBrowser => "entra-browser",
        AuthenticationType::AwsRdsIam { .. } => "aws-rds-iam",
        AuthenticationType::GcpCloudSqlIam { .. } => "gcp-cloud-sql-iam",
        AuthenticationType::AuthToken { .. } => "auth-token",
        AuthenticationType::PostgresOAuth { .. } => "pg-oauth",
        AuthenticationType::Warehouse(auth) => auth.method(),
    }
}

trait CliErrorHint {
    fn with_hint(self, hint: impl Into<String>) -> Self;
}

impl CliErrorHint for CliError {
    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.body.hint = Some(hint.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    fn sample_profile(name: &str, env: ConnectionEnvironment) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            name,
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "unit-test-secret-marker".to_string(),
            },
        );
        profile.name = name.to_string();
        profile.environment = env;
        profile
    }

    #[test]
    fn a_connection_inherits_what_its_client_project_and_environment_say() {
        let group = |name: &str, safety: serde_json::Value| GroupRow {
            name: name.into(),
            safety,
        };
        let mut profile = sample_profile("dev", ConnectionEnvironment::Dev);
        profile.client = Some("Fabrikam".into());
        profile.project = Some("Orders".into());
        let mut store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: vec![profile.clone()],
            environments: vec![],
            clients: vec![group("fabrikam", serde_json::json!({}))],
            projects: vec![group("Other", serde_json::json!({"is_production": true}))],
        };
        assert_eq!(inherited_safety(&store, &profile), (false, false));

        store.clients[0].safety = serde_json::json!({"only_allow_select": true});
        assert_eq!(inherited_safety(&store, &profile), (false, true));

        store.projects[0].name = "orders".into();
        assert_eq!(inherited_safety(&store, &profile), (true, true));
        profile.production_override = Some(false);
        assert_eq!(inherited_safety(&store, &profile), (false, true));
        // The profile itself still counts, whatever the override says.
        profile.environment = ConnectionEnvironment::Production;
        assert_eq!(inherited_safety(&store, &profile), (true, true));
    }

    #[test]
    fn resolves_by_id_then_name() {
        let profile = sample_profile("dev", ConnectionEnvironment::Dev);
        let id = profile.id.0;
        let store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: vec![profile],
            environments: vec![],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        assert_eq!(
            resolve_connection(&store, &id.to_string()).unwrap().name,
            "dev"
        );
        assert_eq!(resolve_connection(&store, "dev").unwrap().id.0, id);
    }

    #[test]
    fn ambiguous_case_insensitive_is_usage_error() {
        let store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: vec![
                sample_profile("Dev", ConnectionEnvironment::Dev),
                sample_profile("dev", ConnectionEnvironment::Test),
            ],
            environments: vec![],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        let err = resolve_connection(&store, "DEV").unwrap_err();
        assert_eq!(err.exit, crate::agent::ExitCode::Usage);
    }

    #[test]
    fn missing_file_is_empty_store() {
        let path = std::env::temp_dir().join(format!(
            "sqlly-missing-store-{}-{}.json",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_file(&path);
        let store = load_store(&path).unwrap();
        assert!(store.profiles.is_empty());
    }

    #[test]
    fn summary_has_no_secret_key() {
        let profile = sample_profile("dev", ConnectionEnvironment::Dev);
        let json = summary(&profile).to_string();
        assert!(!json.contains("unit-test-secret-marker"));
    }

    #[test]
    fn production_enum_flag() {
        let store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: vec![sample_profile("prod", ConnectionEnvironment::Production)],
            environments: vec![],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        assert!(is_production(&store, &store.profiles[0]));
    }

    #[test]
    fn production_environment_name_fallback() {
        let store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: vec![sample_profile("dev", ConnectionEnvironment::Dev)],
            environments: vec![EnvironmentRow {
                id: uuid::Uuid::new_v4(),
                name: "Production".to_string(),
                safety: serde_json::json!({ "is_production": true }),
            }],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        assert!(is_production(&store, &store.profiles[0]));
    }
}

use crate::agent::CliError;
use serde::Deserialize;
use sqlly_core::{AuthenticationType, ConnectionProfile, DatabaseType, groups_named};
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
    /// Set by the app once every client and project in use has an entry.
    #[serde(default)]
    pub groups_checked: bool,
}

impl StoreFile {
    /// Carry "require an approved request" from each client, project and
    /// environment onto the loaded copies of its connections, so every
    /// command refuses writes there. The file is only ever read.
    ///
    /// "SELECT only" is not carried here: the driver would refuse what SQLLY
    /// itself reads with, such as `SHOW CREATE VIEW` for a dump. Commands
    /// that write or run someone's SQL ask [`ensure_direct_writes`] or
    /// [`carry_select_only`].
    fn inherit_approved_changes(&mut self) {
        let mut profiles = std::mem::take(&mut self.profiles);
        for profile in &mut profiles {
            profile.require_approved_changes = inherited_approved_changes(self, profile);
        }
        self.profiles = profiles;
    }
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

/// Why nothing is written to a connection whose group allows SELECT only.
pub const INHERITED_SELECT_ONLY: &str =
    "this connection allows SELECT only: its client, project or environment has that rule";

/// Refuse a command that writes to a connection that inherits "SELECT only",
/// or that needs an approved change request. The connection's own "SELECT
/// only" is refused where the write would happen.
pub fn ensure_direct_writes(
    store: &StoreFile,
    profile: &ConnectionProfile,
) -> Result<(), CliError> {
    refuse_unknown_group(store, profile)?;
    if inherits_select_only(store, profile) {
        return Err(CliError::policy(
            format!("refused: {INHERITED_SELECT_ONLY}"),
            Some("change the rule in the app, or use another connection".into()),
        ));
    }
    if profile.require_approved_changes {
        return Err(CliError::policy(
            format!(
                "refused: {}",
                sqlly_intel::query::safety::APPROVED_CHANGES_REFUSAL
            ),
            Some("prepare the change as a request with `sqlly-cli change`".into()),
        ));
    }
    Ok(())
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
            let names = names_without_entry(&store, &profile);
            if !names.is_empty() {
                eprintln!(
                    "warning: provisioned connection {}: no client or project \"{}\", so it has no rules from there",
                    profile.name,
                    names.join("\", \"")
                );
            }
            store.profiles.push(profile);
        }
    }
    store.inherit_approved_changes();
    Ok(store)
}

fn load_saved_store(path: &Path) -> Result<StoreFile, CliError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let mut store: StoreFile = serde_json::from_str(&text).map_err(|err| {
                CliError::io(format!("failed to parse connections file: {err}"))
                    .with_hint("open the app once to create the store")
            })?;
            store.groups_checked |= sqlly_core::groups_checked_file(path).exists();
            Ok(store)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            profiles: Vec::new(),
            environments: Vec::new(),
            clients: Vec::new(),
            projects: Vec::new(),
            groups_checked: true,
        }),
        Err(err) => Err(CliError::io(err.to_string())),
    }
}

/// The connection a command opens. One that goes through a relay is refused:
/// the relay session lives in the app, and opened from here the address would
/// be another server, or another file. Warns once on stderr when using
/// it sends a password anyone on the network can read.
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
    static WARNED: std::sync::Mutex<Vec<uuid::Uuid>> = std::sync::Mutex::new(Vec::new());
    if profile.sends_readable_password()
        && let Ok(mut warned) = WARNED.lock()
        && !warned.contains(&profile.id.0)
    {
        warned.push(profile.id.0);
        eprintln!(
            "warning: the address of '{}' is not encrypted (http://). Your password and the results can be read on the network. Use https if the server offers it",
            profile.name
        );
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

/// Whether a connection is production, by its environment or by what it
/// inherits.
pub fn is_production(store: &StoreFile, profile: &ConnectionProfile) -> bool {
    inherited_safety(store, profile).0
}

/// Whether a connection is production, and whether it only allows SELECT,
/// counting what its client, project and environment hand down.
pub fn inherited_safety(store: &StoreFile, profile: &ConnectionProfile) -> (bool, bool) {
    let handed_down =
        inherits(store, profile, "is_production") || unknown_group_reason(store, profile).is_some();
    (
        profile.counts_as_production(handed_down),
        profile.block_all_but_select || inherits_select_only(store, profile),
    )
}

/// Whether everything on a connection is rolled back, by its own setting or
/// by its client's, project's or environment's.
pub fn inherited_rollback(store: &StoreFile, profile: &ConnectionProfile) -> bool {
    profile.auto_wrap_rollback || inherits(store, profile, "use_outer_transaction_rollback_scope")
}

/// Whether the connection or a group it belongs to takes data changes only
/// through an approved change request.
pub fn inherited_approved_changes(store: &StoreFile, profile: &ConnectionProfile) -> bool {
    profile.require_approved_changes || inherits(store, profile, "require_approved_changes")
}

/// Whether a group the connection belongs to allows SELECT only, or is not
/// known.
pub fn inherits_select_only(store: &StoreFile, profile: &ConnectionProfile) -> bool {
    inherits(store, profile, "only_allow_select") || unknown_group_reason(store, profile).is_some()
}

fn names_without_entry(store: &StoreFile, profile: &ConnectionProfile) -> Vec<String> {
    sqlly_core::names_without_entry(
        profile,
        &store.clients,
        |row| &row.name,
        &store.projects,
        |row| &row.name,
    )
}

/// Why the connection allows SELECT only if its client or project has no
/// entry. Not before the app has given one to all that had none.
fn unknown_group_reason(store: &StoreFile, profile: &ConnectionProfile) -> Option<String> {
    if !store.groups_checked || profile.provenance.is_managed() {
        return None;
    }
    let names = names_without_entry(store, profile);
    (!names.is_empty()).then(|| sqlly_core::no_entry_reason(&names))
}

/// Refuses a connection whose client or project has no entry, and says how to
/// go on. Asked before [`is_production`], which such a connection counts as.
pub fn refuse_unknown_group(
    store: &StoreFile,
    profile: &ConnectionProfile,
) -> Result<(), CliError> {
    match unknown_group_reason(store, profile) {
        Some(reason) => Err(CliError::policy(format!("refused: {reason}"), None)),
        None => Ok(()),
    }
}

/// Why SELECT only is handed down to the connection.
pub fn select_only_reason(store: &StoreFile, profile: &ConnectionProfile) -> String {
    unknown_group_reason(store, profile).unwrap_or_else(|| INHERITED_SELECT_ONLY.into())
}

/// Puts an inherited "SELECT only" on the copy of a connection that runs
/// someone's SQL, so the driver refuses what writes.
pub fn carry_select_only(store: &StoreFile, profile: &mut ConnectionProfile) {
    profile.block_all_but_select |= inherits_select_only(store, profile);
}

/// Puts "always roll back", own or inherited, on the copy of a connection
/// that runs someone's SQL, and names the rule on stderr.
pub fn carry_rollback(store: &StoreFile, profile: &mut ConnectionProfile) {
    if inherited_rollback(store, profile) {
        eprintln!(
            "note: this connection has the rule \"always roll back\", set on it or on its client, project or environment"
        );
        profile.auto_wrap_rollback = true;
    }
}

fn inherits(store: &StoreFile, profile: &ConnectionProfile, rule: &str) -> bool {
    let flag = |safety: &serde_json::Value| {
        safety
            .get(rule)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    };
    let group = |rows: &[GroupRow], name: &Option<String>| {
        groups_named(rows, name.as_deref(), |row| &row.name)
            .iter()
            .any(|row| flag(&row.safety))
    };
    group(&store.clients, &profile.client)
        || group(&store.projects, &profile.project)
        || profile
            .environment
            .find_entities(&store.environments, |row| &row.name)
            .iter()
            .any(|row| flag(&row.safety))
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
) -> Result<ConnectionProfile, CliError> {
    if let Some(database) = database.filter(|name| !name.trim().is_empty()) {
        let database = sqlly_services::mcp::agent_database::chosen(&profile, &database)
            .map_err(|why| CliError::policy(why, None))?;
        profile.database = Some(database);
    }
    Ok(profile)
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
    // Document stores name the database per request, or have none.
    if profile.database_type.is_document_store() {
        return Ok(String::new());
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

pub(crate) trait CliErrorHint {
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
    use sqlly_core::{ConnectionEnvironment, SecretProvider, SecretRef};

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
            groups_checked: false,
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
        // What a person set on the connection counts everywhere.
        profile.environment = ConnectionEnvironment::Production;
        assert_eq!(inherited_safety(&store, &profile), (false, true));
        profile.production_override = None;
        assert_eq!(inherited_safety(&store, &profile), (true, true));
    }

    #[test]
    fn resolves_by_id_then_name() {
        let profile = sample_profile("dev", ConnectionEnvironment::Dev);
        let id = profile.id.0;
        let store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            groups_checked: false,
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
    fn a_name_without_an_entry_allows_select_only_once_all_were_given_one() {
        let plain = sample_profile("dev", ConnectionEnvironment::Dev);
        let mut profile = plain.clone();
        profile.client = Some("Acme".into());
        let store = |text: &str| serde_json::from_str::<StoreFile>(text).unwrap();
        let before = store(r#"{"version": 4}"#);
        assert!(ensure_direct_writes(&before, &profile).is_ok());

        let mut after = store(r#"{"version": 4, "groups_checked": true}"#);
        assert!(ensure_direct_writes(&after, &plain).is_ok());
        assert_eq!(inherited_safety(&after, &plain), (false, false));
        let refusal = ensure_direct_writes(&after, &profile).unwrap_err();
        assert!(refusal.body.message.contains("\"Acme\""));
        assert_eq!(inherited_safety(&after, &profile), (true, true));
        let mut run = profile.clone();
        carry_select_only(&after, &mut run);
        assert!(run.block_all_but_select);

        let mut managed = profile.clone();
        managed.provenance = sqlly_core::ConnectionProvenance::Provisioned;
        assert!(ensure_direct_writes(&after, &managed).is_ok());
        after.clients.push(GroupRow {
            name: "ACME".into(),
            safety: serde_json::Value::Null,
        });
        assert!(ensure_direct_writes(&after, &profile).is_ok());
    }

    #[test]
    fn groups_of_the_same_name_all_count() {
        let mut profile = sample_profile("dev", ConnectionEnvironment::Dev);
        profile.client = Some("Billing".into());
        let row = |name: &str, on: bool| EnvironmentRow {
            id: uuid::Uuid::new_v4(),
            name: name.into(),
            safety: serde_json::json!({"only_allow_select": on}),
        };
        let mut store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            groups_checked: false,
            profiles: Vec::new(),
            environments: vec![row("Dev", false), row("DEV", true)],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        assert!(inherits_select_only(&store, &profile));
        assert_eq!(inherited_safety(&store, &profile), (false, true));

        store.environments.pop();
        assert!(!inherits_select_only(&store, &profile));
        store.clients = vec![GroupRow {
            name: " billing ".into(),
            safety: serde_json::json!({"only_allow_select": true}),
        }];
        assert!(inherits_select_only(&store, &profile));
        assert_eq!(inherited_safety(&store, &profile), (false, true));
    }

    #[test]
    fn groups_pass_their_write_rules_to_their_connections() {
        for rule in ["require_approved_changes", "only_allow_select"] {
            let safety = serde_json::json!({ rule: true });
            let group = |name: &str| GroupRow {
                name: name.into(),
                safety: safety.clone(),
            };
            let mut in_client = sample_profile("client", ConnectionEnvironment::Dev);
            in_client.client = Some("ACME".into());
            let mut in_project = sample_profile("project", ConnectionEnvironment::Dev);
            in_project.project = Some("Billing".into());
            let mut store = StoreFile {
                version: 1,
                groups_checked: false,
                profiles: vec![
                    in_client,
                    in_project,
                    sample_profile("staging", ConnectionEnvironment::Staging),
                    sample_profile("free", ConnectionEnvironment::Dev),
                ],
                environments: vec![EnvironmentRow {
                    id: uuid::Uuid::new_v4(),
                    name: "Staging".into(),
                    safety: safety.clone(),
                }],
                clients: vec![group("Acme")],
                projects: vec![group("Billing")],
                tunnel_profiles: Vec::new(),
            };
            store.inherit_approved_changes();
            let select_only = rule == "only_allow_select";
            for (profile, inherits) in store.profiles.iter().zip([true, true, true, false]) {
                let name = &profile.name;
                // SQLLY's own reads get the connection without the flag.
                assert!(!profile.block_all_but_select, "{rule} {name}");
                let mut run = profile.clone();
                carry_select_only(&store, &mut run);
                assert_eq!(run.block_all_but_select, inherits && select_only);
                assert_eq!(profile.require_approved_changes, inherits && !select_only);
                let refused = ensure_direct_writes(&store, profile).is_err();
                assert_eq!(refused, inherits, "{rule} {name}");
            }
        }
    }

    #[test]
    fn ambiguous_case_insensitive_is_usage_error() {
        let store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            groups_checked: false,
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
            groups_checked: false,
            profiles: vec![sample_profile("prod", ConnectionEnvironment::Production)],
            environments: vec![],
            clients: Vec::new(),
            projects: Vec::new(),
        };
        assert!(is_production(&store, &store.profiles[0]));
    }

    /// The app answers the same cases in its `group_tests`.
    #[test]
    fn production_is_decided_as_in_the_app() {
        let table =
            include_str!("../../../../crates/sqlly-core/tests/fixtures/production_cases.json");
        let mut table: serde_json::Value = serde_json::from_str(table).unwrap();
        let mut store: StoreFile = serde_json::from_value(table["store"].take()).unwrap();
        for case in table["cases"].as_array().unwrap() {
            let name = case["connection"].as_str().unwrap();
            let profile = find_connection(&store, name).unwrap();
            let production = is_production(&store, &profile);
            assert_eq!(production, case["production"].as_bool().unwrap(), "{name}");
        }
        // Before the app has given every name an entry, an unknown one says
        // nothing.
        store.groups_checked = false;
        for name in ["unknown client", "unknown project"] {
            let profile = find_connection(&store, name).unwrap();
            assert!(!is_production(&store, &profile), "{name}");
        }
    }

    /// The entry for production says nothing about the other environments.
    #[test]
    fn only_what_a_connection_belongs_to_makes_it_production() {
        let production = serde_json::json!({ "is_production": true });
        let mut store = StoreFile {
            tunnel_profiles: Vec::new(),
            version: 1,
            groups_checked: false,
            profiles: Vec::new(),
            environments: vec![EnvironmentRow {
                id: uuid::Uuid::new_v4(),
                name: "Production".to_string(),
                safety: production.clone(),
            }],
            clients: vec![GroupRow {
                name: "Acme".into(),
                safety: production.clone(),
            }],
            projects: Vec::new(),
        };
        let mut profile = sample_profile("dev", ConnectionEnvironment::Dev);
        assert!(!is_production(&store, &profile));

        profile.client = Some("Acme".into());
        assert!(is_production(&store, &profile));
        profile.client = None;
        store.environments[0].name = "Dev".into();
        assert!(is_production(&store, &profile));
    }

    #[test]
    fn only_a_login_over_plain_http_elsewhere_is_readable() {
        let readable = |server: &str, user: &str| {
            let mut profile = ConnectionProfile::sql_login(
                "m",
                server,
                user,
                sqlly_core::SecretRef::empty_in_memory(),
            );
            profile.database_type = sqlly_core::DatabaseType::AnalysisServices;
            profile.sends_readable_password()
        };
        assert!(readable("http://bi.example/olap/msmdpump.dll", "ann"));
        assert!(!readable("http://bi.example/olap/msmdpump.dll", ""));
        assert!(!readable("https://bi.example/olap/msmdpump.dll", "ann"));
        assert!(!readable("http://127.0.0.2:80/olap/msmdpump.dll", "ann"));
        assert!(!readable("http://[::1]/olap/msmdpump.dll", "ann"));
        assert!(!readable("http://localhost/olap/msmdpump.dll", "ann"));
    }
}

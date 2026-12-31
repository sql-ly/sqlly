use serde::Deserialize;
use sqlly_core::connection::{
    AuthenticationType, ConnectionEnvironment, ConnectionProfile, TunnelProfile,
};
use sqlly_intel::query::safety::ProductionGuard;
use uuid::Uuid;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SafetyView {
    #[serde(default)]
    pub only_allow_select: bool,
    #[serde(default)]
    pub require_approved_changes: bool,
    #[serde(default)]
    pub is_production: bool,
    #[serde(default)]
    pub use_outer_transaction_rollback_scope: bool,
    #[serde(default)]
    pub use_confirmation_dialog: bool,
    #[serde(default)]
    pub require_ai_review_for_data_changes: bool,
    #[serde(default)]
    pub require_touch_id_to_connect: bool,
    #[serde(default)]
    pub require_touch_id_for_non_select: bool,
}

/// Everything that applies to one connection: its own settings combined with
/// those of its environment, client and project. A group can add a protection
/// but never remove one, as in the app.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveRules {
    pub production: bool,
    pub select_only: bool,
    /// Data changes only through an approved change request, which an agent
    /// cannot make: neither break-glass nor full access lifts it.
    pub approved_changes_only: bool,
    pub rollback_wrap: bool,
    pub confirm_changes: bool,
    pub ai_review: bool,
    pub touch_id_to_connect: bool,
    pub touch_id_for_changes: bool,
}

impl EffectiveRules {
    /// Whether statements that change data are refused, whatever the reason.
    pub fn reads_only(&self) -> bool {
        self.select_only || self.approved_changes_only
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnvironmentView {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub safety: SafetyView,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StoreView {
    #[serde(default)]
    pub profiles: Vec<ConnectionProfile>,
    #[serde(default)]
    pub environments: Vec<EnvironmentView>,
    #[serde(default)]
    pub clients: Vec<EnvironmentView>,
    #[serde(default)]
    pub projects: Vec<EnvironmentView>,
    #[serde(default)]
    pub tunnel_profiles: Vec<TunnelProfile>,
    /// Set by the app once every client and project in use has an entry.
    #[serde(default)]
    pub groups_checked: bool,
}

fn named<'a>(entities: &'a [EnvironmentView], name: Option<&str>) -> Vec<&'a EnvironmentView> {
    sqlly_core::groups_named(entities, name, |entity| &entity.name)
}

impl StoreView {
    pub fn parse(json: &str) -> Result<Self, String> {
        serde_json::from_str(json).map_err(|error| error.to_string())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn default_path() -> std::path::PathBuf {
        if let Ok(path) = std::env::var("SQLLY_MCP_STORE_PATH") {
            return std::path::PathBuf::from(path);
        }
        if let Some(support) = dirs::config_dir() {
            support.join("SQLLY").join("connections.json")
        } else {
            std::path::PathBuf::from("connections.json")
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn load() -> Result<Self, String> {
        let path = Self::default_path();
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
        let mut store = Self::parse(&text)?;
        store.groups_checked |= sqlly_core::groups_checked_file(&path).exists();
        Ok(store)
    }

    pub fn profile(&self, id: Uuid) -> Option<&ConnectionProfile> {
        self.profiles.iter().find(|profile| profile.id.0 == id)
    }

    pub fn profile_by_name(&self, name: &str) -> Option<&ConnectionProfile> {
        let matches: Vec<_> = self
            .profiles
            .iter()
            .filter(|profile| profile.name.eq_ignore_ascii_case(name))
            .collect();
        if matches.len() == 1 {
            Some(matches[0])
        } else {
            None
        }
    }

    pub fn environment_name(env: ConnectionEnvironment) -> Option<&'static str> {
        env.entity_name()
    }

    fn environment_entities(&self, profile: &ConnectionProfile) -> Vec<&EnvironmentView> {
        profile
            .environment
            .find_entities(&self.environments, |entity| &entity.name)
    }

    /// The rules in force on `profile`, with every group it belongs to folded
    /// in. The app resolves the same way (`SafetyFeatures::effective_for_profile`).
    pub fn effective_rules(&self, profile: &ConnectionProfile) -> EffectiveRules {
        let mut rules = EffectiveRules {
            select_only: profile.block_all_but_select,
            approved_changes_only: profile.require_approved_changes,
            rollback_wrap: profile.auto_wrap_rollback,
            confirm_changes: profile.confirm_data_changes,
            ..Default::default()
        };
        let groups = [
            named(&self.clients, profile.client.as_deref()),
            named(&self.projects, profile.project.as_deref()),
            self.environment_entities(profile),
        ];
        for group in groups.into_iter().flatten() {
            let safety = &group.safety;
            rules.production |= safety.is_production;
            rules.select_only |= safety.only_allow_select;
            rules.approved_changes_only |= safety.require_approved_changes;
            rules.rollback_wrap |= safety.use_outer_transaction_rollback_scope;
            rules.confirm_changes |= safety.use_confirmation_dialog;
            rules.ai_review |= safety.require_ai_review_for_data_changes;
            rules.touch_id_to_connect |= safety.require_touch_id_to_connect;
            rules.touch_id_for_changes |= safety.require_touch_id_for_non_select;
        }
        // Rules that are unknown may be any.
        let unknown = !self.unknown_groups(profile).is_empty();
        rules.select_only |= unknown;
        rules.production |= unknown;
        rules.production = profile.counts_as_production(rules.production);
        rules
    }

    /// The client and project names of `profile` without an entry, whose rules
    /// are therefore unknown.
    fn unknown_groups(&self, profile: &ConnectionProfile) -> Vec<String> {
        if !self.groups_checked || profile.provenance.is_managed() {
            return Vec::new();
        }
        sqlly_core::names_without_entry(
            profile,
            &self.clients,
            |entity| &entity.name,
            &self.projects,
            |entity| &entity.name,
        )
    }

    /// Why the connection is protected if its client or project has no entry.
    pub fn unknown_group_refusal(&self, profile: &ConnectionProfile) -> Option<String> {
        let names = self.unknown_groups(profile);
        (!names.is_empty()).then(|| format!("refused: {}", sqlly_core::no_entry_reason(&names)))
    }

    pub fn production_guard(&self, profile: &ConnectionProfile) -> ProductionGuard {
        ProductionGuard {
            is_production: self.effective_rules(profile).production,
        }
    }

    pub fn forces_select_only(&self, profile: &ConnectionProfile) -> bool {
        self.effective_rules(profile).reads_only()
    }

    /// Why an agent may not change data on `profile` because of the
    /// connection's own rules, if it may not.
    pub fn write_refusal(&self, profile: &ConnectionProfile) -> Option<String> {
        let rules = self.effective_rules(profile);
        if let Some(unknown) = self.unknown_group_refusal(profile) {
            Some(unknown)
        } else if rules.select_only {
            Some("refused: this connection is configured as SELECT-only in SQLLY".into())
        } else if rules.approved_changes_only {
            Some(
                "refused: this connection only accepts data changes through an approved change request in SQLLY"
                    .into(),
            )
        } else {
            None
        }
    }

    /// Copy the named tunnel a profile points at onto the profile, as the app
    /// does when it connects.
    pub fn resolve_tunnel(&self, profile: &mut ConnectionProfile) -> Result<(), String> {
        let Some(id) = profile.tunnel_profile else {
            return Ok(());
        };
        let tunnel = self
            .tunnel_profiles
            .iter()
            .find(|tunnel| tunnel.id == id)
            .ok_or_else(|| {
                "this connection uses a tunnel profile that no longer exists; pick another one in SQLLY"
                    .to_string()
            })?;
        profile.transport = tunnel.chain.clone();
        profile.ssh_tunnel = profile.transport.ssh.clone();
        Ok(())
    }
}

/// Runtime-only copy with the keyring secret resolved into `InMemory`, for the
/// PostgreSQL/MySQL drivers that do not call `resolve_secret` themselves.
/// Never persisted, never logged.
#[cfg(not(target_arch = "wasm32"))]
pub fn hydrate_profile(mut profile: ConnectionProfile) -> Result<ConnectionProfile, String> {
    if matches!(
        profile.authentication,
        AuthenticationType::EntraBrowser
            | AuthenticationType::EntraDeviceCode
            | AuthenticationType::AwsRdsIam { .. }
            | AuthenticationType::GcpCloudSqlIam { .. }
    ) {
        return Ok(profile);
    }
    // SQL-login passwords and libSQL auth tokens share the keyring path.
    if let Some(secret_ref) = profile.authentication.secret_ref()
        && secret_ref.provider == sqlly_core::SecretProvider::MacOsKeychain
    {
        let password = sqlly_core::secret_resolver::resolve_secret(secret_ref)
            .map_err(|error| error.to_string())?;
        if let Some(secret_ref) = profile.authentication.secret_ref_mut() {
            secret_ref.provider = sqlly_core::SecretProvider::InMemory;
            secret_ref.key = password;
        }
    }
    Ok(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    const FIXTURE: &str = r#"{
        "version": 1,
        "profiles": [
            {
                "id": "11111111-1111-1111-1111-111111111111",
                "name": "prod-db",
                "server": "prod.example.com",
                "port": 1433,
                "database": "app",
                "environment": "PRODUCTION",
                "authentication": { "SqlLogin": { "username": "sa", "secret_ref": { "provider": "InMemory", "key": "x" } } },
                "encrypt": true,
                "trust_server_certificate": false,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            },
            {
                "id": "22222222-2222-2222-2222-222222222222",
                "name": "dev-db",
                "server": "localhost",
                "port": 1433,
                "database": "app",
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "sa", "secret_ref": { "provider": "InMemory", "key": "x" } } },
                "encrypt": true,
                "trust_server_certificate": false,
                "timeout_seconds": 30,
                "application_name": "SQLLY",
                "production_override": true
            }
        ],
        "environments": [
            { "name": "Production", "safety": { "is_production": true } }
        ]
    }"#;

    #[test]
    fn parse_fixture() {
        let store = StoreView::parse(FIXTURE).unwrap();
        assert_eq!(store.profiles.len(), 2);
    }

    #[test]
    fn a_name_without_an_entry_allows_select_only_once_all_were_given_one() {
        let mut store = StoreView::parse(FIXTURE).unwrap();
        let plain = store.profiles[1].clone();
        let mut profile = plain.clone();
        profile.project = Some("Billing".into());
        assert!(!store.forces_select_only(&profile), "not before the app");

        store.groups_checked = true;
        assert!(store.write_refusal(&plain).is_none());
        let refusal = store.write_refusal(&profile).expect("refused");
        assert!(refusal.contains("\"Billing\"") && refusal.contains("create"));
        assert!(store.effective_rules(&profile).select_only);

        let mut managed = profile.clone();
        managed.provenance = sqlly_core::ConnectionProvenance::Provisioned;
        assert!(store.write_refusal(&managed).is_none());
        store.projects = vec![EnvironmentView {
            name: "billing".into(),
            safety: SafetyView::default(),
        }];
        assert!(store.write_refusal(&profile).is_none());
    }

    /// The app and the CLI answer the same cases.
    #[test]
    fn production_is_decided_as_in_the_app() {
        let table = include_str!("../../../sqlly-core/tests/fixtures/production_cases.json");
        let mut table: serde_json::Value = serde_json::from_str(table).unwrap();
        let store: StoreView = serde_json::from_value(table["store"].take()).unwrap();
        for case in table["cases"].as_array().unwrap() {
            let name = case["connection"].as_str().unwrap();
            let profile = store.profile_by_name(name).unwrap();
            let production = store.effective_rules(profile).production;
            assert_eq!(production, case["production"].as_bool().unwrap(), "{name}");
        }
    }

    #[test]
    fn groups_of_the_same_name_all_count() {
        let mut store = StoreView::parse(FIXTURE).unwrap();
        let group = |name: &str, only_allow_select| EnvironmentView {
            name: name.into(),
            safety: SafetyView {
                only_allow_select,
                ..Default::default()
            },
        };
        let mut profile = store.profiles[1].clone();
        profile.client = Some("Billing".into());
        store.clients = vec![group("Billing", false)];
        assert!(!store.forces_select_only(&profile));
        store.clients.push(group(" billing", true));
        assert!(store.forces_select_only(&profile));
        store.clients.clear();
        store.environments = vec![group("Dev", false), group("DEV", true)];
        assert!(store.forces_select_only(&profile));
    }

    #[test]
    fn profile_by_name_case_insensitive() {
        let store = StoreView::parse(FIXTURE).unwrap();
        assert!(store.profile_by_name("DEV-DB").is_some());
        assert!(store.profile_by_name("missing").is_none());
    }

    #[test]
    fn profile_by_name_duplicate_returns_none() {
        let mut store = StoreView::parse(FIXTURE).unwrap();
        store.profiles.push(store.profiles[0].clone());
        assert!(store.profile_by_name("prod-db").is_none());
    }

    #[test]
    fn production_guard_production_profile() {
        let store = StoreView::parse(FIXTURE).unwrap();
        let profile = store.profile_by_name("prod-db").unwrap();
        assert!(store.production_guard(profile).is_production);
    }

    #[test]
    fn production_guard_override_true() {
        let store = StoreView::parse(FIXTURE).unwrap();
        let profile = store.profile_by_name("dev-db").unwrap();
        assert!(store.production_guard(profile).is_production);
    }

    #[test]
    fn production_without_entity_flag_still_production() {
        let store = StoreView::parse(
            r#"{
            "profiles": [{
                "id": "33333333-3333-3333-3333-333333333333",
                "name": "p",
                "server": "x",
                "port": 1,
                "environment": "PRODUCTION",
                "authentication": { "SqlLogin": { "username": "sa", "secret_ref": { "provider": "InMemory", "key": "x" } } },
                "encrypt": true,
                "trust_server_certificate": false,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            }],
            "environments": []
        }"#,
        )
        .unwrap();
        let profile = &store.profiles[0];
        assert!(store.production_guard(profile).is_production);
    }

    #[test]
    fn forces_select_only_from_entity() {
        let store = StoreView::parse(
            r#"{
            "profiles": [{
                "id": "44444444-4444-4444-4444-444444444444",
                "name": "p",
                "server": "x",
                "port": 1,
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "sa", "secret_ref": { "provider": "InMemory", "key": "x" } } },
                "encrypt": true,
                "trust_server_certificate": false,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            }],
            "environments": [{ "name": "Development", "safety": { "only_allow_select": true } }]
        }"#,
        )
        .unwrap();
        assert!(store.forces_select_only(&store.profiles[0]));
    }

    /// The app seeds the built-in DEV environment entity as "Dev"; protections
    /// set on it must reach DEV profiles (they used to look for "Development").
    #[test]
    fn forces_select_only_from_built_in_dev_entity() {
        let store = StoreView::parse(
            r#"{
            "profiles": [{
                "id": "55555555-5555-5555-5555-555555555555",
                "name": "p",
                "server": "x",
                "port": 1,
                "environment": "DEV",
                "authentication": { "SqlLogin": { "username": "sa", "secret_ref": { "provider": "InMemory", "key": "x" } } },
                "encrypt": true,
                "trust_server_certificate": false,
                "timeout_seconds": 30,
                "application_name": "SQLLY"
            }],
            "environments": [{ "name": "Dev", "safety": { "only_allow_select": true } }]
        }"#,
        )
        .unwrap();
        assert!(store.forces_select_only(&store.profiles[0]));
    }

    #[test]
    fn hydrate_in_memory_passthrough() {
        let profile = ConnectionProfile::sql_login(
            "t",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".into(),
            },
        );
        #[cfg(not(target_arch = "wasm32"))]
        {
            let hydrated = hydrate_profile(profile.clone()).unwrap();
            let AuthenticationType::SqlLogin { secret_ref, .. } = &hydrated.authentication else {
                panic!("expected sql login");
            };
            assert_eq!(secret_ref.key, "pw");
        }
        let _ = profile;
    }

    fn grouped_store(group: &str, safety: &str) -> StoreView {
        let mut store = StoreView::parse(FIXTURE).unwrap();
        let entity =
            serde_json::from_str(&format!("{{\"name\":\"Acme\",\"safety\":{safety}}}")).unwrap();
        let profile = &mut store.profiles[1];
        profile.production_override = None;
        match group {
            "client" => {
                profile.client = Some(" acme ".into());
                store.clients.push(entity);
            }
            _ => {
                profile.project = Some("ACME".into());
                store.projects.push(entity);
            }
        }
        store
    }

    #[test]
    fn a_client_or_project_marked_production_makes_its_connections_production() {
        for group in ["client", "project"] {
            let store = grouped_store(group, "{\"is_production\":true}");
            let profile = &store.profiles[1];
            assert!(store.production_guard(profile).is_production, "{group}");
        }
    }

    #[test]
    fn a_client_or_project_can_add_protections() {
        for group in ["client", "project"] {
            let store = grouped_store(
                group,
                "{\"only_allow_select\":true,\"require_touch_id_to_connect\":true}",
            );
            let rules = store.effective_rules(&store.profiles[1]);
            assert!(rules.select_only && rules.touch_id_to_connect, "{group}");
            assert!(!rules.production, "{group}");
        }
    }

    #[test]
    fn the_approved_request_rule_keeps_agents_to_reads() {
        for group in ["client", "project"] {
            let store = grouped_store(group, "{\"require_approved_changes\":true}");
            let profile = &store.profiles[1];
            let rules = store.effective_rules(profile);
            assert!(rules.approved_changes_only && !rules.select_only, "{group}");
            assert!(store.forces_select_only(profile), "{group}");
            let refusal = store.write_refusal(profile).expect("writes refused");
            assert!(refusal.contains("approved change request"), "{refusal}");
        }
        let mut store = StoreView::parse(FIXTURE).unwrap();
        assert!(store.write_refusal(&store.profiles[1]).is_none());
        store.profiles[1].require_approved_changes = true;
        assert!(store.forces_select_only(&store.profiles[1]));
    }

    #[test]
    fn a_missing_tunnel_profile_is_an_error_not_a_direct_connection() {
        let store = StoreView::parse(FIXTURE).unwrap();
        let mut profile = store.profiles[1].clone();
        assert!(store.resolve_tunnel(&mut profile).is_ok());
        profile.tunnel_profile = Some(Uuid::new_v4());
        assert!(store.resolve_tunnel(&mut profile).is_err());
    }
}

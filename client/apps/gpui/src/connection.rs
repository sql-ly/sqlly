use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sqlly_core::{
    AuthenticationType, ConnectionId, ConnectionProfile, ExportedClientEntity,
    ExportedEnvironmentEntity, ExportedProjectEntity, ExportedSafetyFeatures,
    ExportedSqlAuthAccount, ProfileExportBundle, SecretProvider, SecretRef, TransportChain,
    TunnelProfile, TunnelProfileId, saved_tunnel::hops_text,
};
#[cfg(test)]
use sqlly_core::{PROFILE_EXPORT_VERSION, export_profile};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

use crate::entra_grouping::ServerGroupingMode;

/// `connections.json` is written at the shared config version; see
/// [`crate::config_version`].
const STORE_VERSION: u32 = crate::config_version::CONFIG_VERSION;

/// Query-protection options attached to a client / project / environment entity.
/// Port of `SafetyFeatures` in `ConnectionModel.swift` (8 fields, all default
/// `false`). The lenient decoder mirrors Swift's `decodeIfPresent ?? false`:
/// every field is `#[serde(default)]` so partial / legacy JSON still loads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyFeatures {
    #[serde(default)]
    pub use_outer_transaction_rollback_scope: bool,
    #[serde(default)]
    pub only_allow_select: bool,
    #[serde(default)]
    pub use_confirmation_dialog: bool,
    #[serde(default)]
    pub require_ai_review_for_data_changes: bool,
    #[serde(default)]
    pub require_approved_changes: bool,
    #[serde(default)]
    pub allow_unconstrained_update: bool,
    #[serde(default)]
    pub allow_unconstrained_delete: bool,
    #[serde(default)]
    pub require_touch_id_to_connect: bool,
    #[serde(default)]
    pub require_touch_id_for_non_select: bool,
    #[serde(default)]
    pub is_production: bool,
}

/// A configurable client. Mirrors `ClientEntity` in `ConnectionModel.swift`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientEntity {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub color_hex: Option<String>,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub safety: SafetyFeatures,
}

/// A configurable project. Mirrors `ProjectEntity` in `ConnectionModel.swift`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntity {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub color_hex: Option<String>,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub safety: SafetyFeatures,
}

/// A configurable environment. Mirrors `EnvironmentEntity` in
/// `ConnectionModel.swift`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentEntity {
    pub id: Uuid,
    pub name: String,
    #[serde(default)]
    pub color_hex: Option<String>,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub safety: SafetyFeatures,
}

/// Non-secret metadata for a reusable SQL authentication account. Passwords
/// are stored separately in the OS keychain under this stable id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlAuthAccount {
    pub id: Uuid,
    pub name: String,
    pub username: String,
}

/// Fixed-UUID built-in environments seeded into every fresh store, mirroring
/// `ConnectionStoreData.builtInEnvironments` in `ConnectionModel.swift`
/// (`...0001` = Dev, `...0002` = Test, `...0003` = Staging, `...0004` =
/// Production).
pub fn built_in_environments() -> Vec<EnvironmentEntity> {
    let mk = |suffix: u8, name: &str, production: bool| EnvironmentEntity {
        id: Uuid::from_bytes([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, suffix]),
        name: name.to_string(),
        color_hex: None,
        image_path: None,
        safety: SafetyFeatures {
            is_production: production,
            ..Default::default()
        },
    };
    vec![
        mk(1, "Dev", false),
        mk(2, "Test", false),
        mk(3, "Staging", false),
        mk(4, "Production", true),
    ]
}

/// Fixed identifier for the browser preview's bundled Northwind sample
/// connection, so re-seeding stays idempotent across tab reloads.
#[cfg(target_arch = "wasm32")]
pub const BROWSER_SAMPLE_PROFILE_ID: Uuid = Uuid::from_bytes([
    0x5B, 0xAA, 0x11, 0xE5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01,
]);

/// Ensure the browser preview's sample connection exists in the store and
/// return it. The browser query and metadata services ignore a profile's
/// server and credentials — a query runs against whatever database is open in
/// the tab — so this profile is only the explorer / query-bar handle the user
/// sees and connects to. Idempotent: seeded once, reused on later reloads.
#[cfg(target_arch = "wasm32")]
pub fn ensure_browser_sample_profile() -> ConnectionProfile {
    let store = ConnectionStore::global();
    if let Some(existing) = store.get(BROWSER_SAMPLE_PROFILE_ID) {
        return existing;
    }
    let mut profile = ConnectionProfile::sql_login(
        crate::localization::text("connections.store.browser_northwind_sample_name"),
        crate::localization::text("connections.store.browser_northwind_sample_server"),
        "preview",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.id = ConnectionId(BROWSER_SAMPLE_PROFILE_ID);
    profile.database = Some("main".to_string());
    store.add(profile.clone());
    profile
}

/// Fixed identifier for the browser's PGlite Chinook sample connection, so
/// re-seeding stays idempotent across tab reloads.
#[cfg(target_arch = "wasm32")]
pub const BROWSER_PGLITE_PROFILE_ID: Uuid = Uuid::from_bytes([
    0x5B, 0xAA, 0x11, 0xE5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x02,
]);

/// Ensure the PGlite Chinook sample connection exists in the store and return
/// it. Unlike the SQLite sample, this profile's engine type matters: it is
/// marked Postgres, which routes its queries and metadata to the in-tab
/// PGlite instance (a real Postgres with Chinook loaded by the host page) and
/// selects the Postgres dialect for IntelliSense. Server and credentials are
/// still cosmetic. Idempotent: seeded once, reused on later reloads.
#[cfg(target_arch = "wasm32")]
pub fn ensure_browser_pglite_profile() -> ConnectionProfile {
    use sqlly_core::DatabaseType;

    let store = ConnectionStore::global();
    if let Some(existing) = store.get(BROWSER_PGLITE_PROFILE_ID) {
        return existing;
    }
    let mut profile = ConnectionProfile::sql_login(
        crate::localization::text("connections.store.browser_chinook_sample_name"),
        crate::localization::text("connections.store.browser_chinook_sample_server"),
        "preview",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    profile.id = ConnectionId(BROWSER_PGLITE_PROFILE_ID);
    profile.database_type = DatabaseType::Postgres;
    profile.port = 5432;
    profile.database = Some("postgres".to_string());
    store.add(profile.clone());
    profile
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionStoreData {
    pub version: u32,
    pub profiles: Vec<ConnectionProfile>,
    #[serde(default)]
    pub clients: Vec<ClientEntity>,
    #[serde(default)]
    pub projects: Vec<ProjectEntity>,
    #[serde(default)]
    pub environments: Vec<EnvironmentEntity>,
    #[serde(default)]
    pub sql_auth_accounts: Vec<SqlAuthAccount>,
    #[serde(default)]
    pub server_grouping: ServerGroupingMode,
    #[serde(default)]
    pub tunnel_profiles: Vec<TunnelProfile>,
    /// Every client and project name had an entry once. From then on a name
    /// without one means that its rules are missing.
    #[serde(default)]
    pub groups_checked: bool,
}

impl Default for ConnectionStoreData {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            profiles: Vec::new(),
            clients: Vec::new(),
            projects: Vec::new(),
            environments: built_in_environments(),
            sql_auth_accounts: Vec::new(),
            server_grouping: ServerGroupingMode::default(),
            tunnel_profiles: Vec::new(),
            groups_checked: true,
        }
    }
}

pub struct ConnectionStore {
    inner: RwLock<ConnectionStoreData>,
    path: PathBuf,
    /// When set, the on-disk file was corrupt on load and must not be
    /// overwritten; holds the reason so startup can tell the user.
    load_error: Option<String>,
    /// When set, the connections and labels were handed over by a relay
    /// proxy for this session: they are read-only, live only in memory, and
    /// are never persisted (the proxy re-sends them on the next load).
    proxied: AtomicBool,
    /// Connections added for this session only (a connection URL opened
    /// from the command line, Gridex #18): listed like any other, never
    /// written to the saved connections file.
    unsaved: RwLock<std::collections::HashSet<Uuid>>,
    /// Why provisioned connections were skipped or a provisioning file
    /// could not be read, so startup can tell the user instead of the
    /// connection silently not appearing.
    provisioning_warnings: RwLock<Vec<String>>,
    /// Those of them that say a connection was not loaded.
    provisioning_not_loaded: RwLock<Vec<String>>,
    /// How often each connection was edited, so a form or a sign-in from
    /// before an edit can tell.
    edits: RwLock<std::collections::HashMap<Uuid, Edits>>,
    /// Columns masked or unmasked in a proxied session, in order. Nothing
    /// else keeps them when a reconnect brings a new listing.
    session_masking: RwLock<Vec<SessionMask>>,
    /// The connections that are gone, for the masks of their results still on
    /// screen.
    departed: RwLock<std::collections::HashMap<Uuid, Departed>>,
    /// Clients and projects renamed since the start: an open window keeps the
    /// connection it was opened with, and the name that had then.
    renamed: RwLock<Vec<Renamed>>,
    /// The entries that were added for names without one, each with its
    /// connections.
    added_groups: Vec<(String, Vec<String>)>,
}

struct Renamed {
    group: GroupKind,
    from: String,
    to: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupKind {
    Client,
    Project,
}

/// Why a client, project or environment was not changed: connections find it
/// by its name and would have lost its rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupRefusal {
    /// The connections that belong to it.
    InUse(Vec<String>),
    /// The connections that cannot follow a new name: an environment is one of
    /// a fixed set, and a provisioned connection is not saved here.
    NameFixed(Vec<String>),
    /// Another one has the name.
    NameTaken,
}

impl GroupRefusal {
    /// The first connections, for a line of text.
    pub fn connections(&self) -> String {
        const SHOWN: usize = 5;
        let (Self::InUse(names) | Self::NameFixed(names)) = self else {
            return String::new();
        };
        let mut text = names[..names.len().min(SHOWN)].join(", ");
        if names.len() > SHOWN {
            text.push_str(", …");
        }
        text
    }
}

#[derive(Default, Clone)]
struct Edits {
    count: u64,
    /// The database the connection named before the latest edit.
    was_database: Option<String>,
}

/// `profile` without what the explorer, the results and connection attempts
/// note on it.
/// Forms carry these over, and none decides who signs in or what is read.
fn edited_part(profile: &ConnectionProfile) -> ConnectionProfile {
    let mut profile = profile.clone();
    profile.status = Default::default();
    profile.favorite = false;
    profile.redis_db_aliases = Default::default();
    profile.redis_visible_databases = Default::default();
    profile.hidden_schemas = Default::default();
    profile.masking = Default::default();
    profile.provenance = sqlly_core::ConnectionProvenance::Manual;
    profile
}

/// Whether this session's connections come from a relay proxy (see
/// [`ConnectionStore::replace_with_proxied`]). Every add/edit/delete/import
/// affordance consults this and disables itself while it is true.
pub fn connections_are_proxied() -> bool {
    ConnectionStore::global().is_proxied()
}

/// Whether a profile came from a provisioning file or environment variable
/// (and is therefore never saved and read-only in the editors).
pub fn is_provisioned(profile: &ConnectionProfile) -> bool {
    profile.provenance == sqlly_core::ConnectionProvenance::Provisioned
}

/// Whether the stored connection `id` is provisioned.
pub fn connection_is_provisioned(id: Uuid) -> bool {
    ConnectionStore::global()
        .get(id)
        .is_some_and(|profile| is_provisioned(&profile))
}

/// Names the connections of `profiles` that send a password anyone on the
/// network can read.
pub fn readable_password_warning<'a>(
    profiles: impl IntoIterator<Item = &'a ConnectionProfile>,
) -> Option<String> {
    let names: Vec<&str> = profiles
        .into_iter()
        .filter(|p| p.sends_readable_password())
        .map(|p| p.name.as_str())
        .collect();
    (!names.is_empty()).then(|| {
        crate::localization::format(
            "semantic_model.form.readable_passwords",
            &[("names", &names.join(", "))],
        )
    })
}

/// The form a profile was built from, for [`carry_hidden_fields`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProfileForm {
    /// The connection dialog.
    Dialog,
    /// The shorter form in Manage Connections.
    Inline,
}

/// Copy onto `profile`, just built from `form`, what that form has no control
/// for from `source`, the connection it was opened on (or the copy of it).
///
/// Every field is named, without `..`: a new one does not compile until it is
/// decided here. Leaving one out silently resets it on every save, which is
/// how saving a connection once deleted its masks.
pub(crate) fn carry_hidden_fields(
    form: ProfileForm,
    profile: &mut ConnectionProfile,
    source: &ConnectionProfile,
) {
    let ConnectionProfile {
        // On both forms.
        id: _,
        name: _,
        server: _,
        port: _,
        database: _,
        database_type,
        environment,
        client: _,
        project: _,
        authentication: _,
        encrypt: _,
        trust_server_certificate: _,
        tls_mode: _,
        tls_ca_file: _,
        tls_client_cert_file: _,
        tls_client_key_file: _,
        timeout_seconds: _,
        auto_wrap_rollback,
        block_all_but_select,
        require_approved_changes: _,
        entra_account: _,
        startup_sql: _,
        notes: _,
        engine_auto_detect: _,
        lance_remote: _,
        warehouse: _,
        oracle_options: _,
        // Fetched again for each session.
        runtime_entra_access_token: _,
        runtime_cloud_iam_token: _,
        runtime_database_user: _,
        // On neither.
        masking,
        provenance,
        status,
        favorite,
        application_name,
        redis_db_aliases,
        redis_visible_databases,
        hidden_schemas,
        confirm_redis_flush_commands,
        redis_continue_on_error,
        enforce_read_only,
        rollback_policy_defaulted,
        // Only on the dialog.
        ai_may_read_files,
        route,
        ssh_tunnel,
        tunnel_profile,
        transport,
        confirm_data_changes,
        allow_unbounded_mutations,
        production_override,
        display_time_zone,
        redis_entra_user,
        redis_key_delimiter,
        redis_sentinel,
        redis_cluster,
        tls_trust_os_roots,
        tls_direct,
        clickhouse_native_port,
        // Only on the dialog, and only for a semantic model.
        semantic_model,
        // Only on the inline form.
        statement_timeout_seconds,
    } = source;
    let lance = profile.database_type.is_lance();
    let same_engine = profile.database_type == *database_type;

    profile.masking = masking.clone();
    profile.provenance = *provenance;
    profile.status = status.clone();
    profile.favorite = *favorite;
    profile.application_name = application_name.clone();
    profile.redis_db_aliases = redis_db_aliases.clone();
    profile.redis_visible_databases = redis_visible_databases.clone();
    profile.hidden_schemas = hidden_schemas.clone();
    profile.confirm_redis_flush_commands = *confirm_redis_flush_commands;
    profile.redis_continue_on_error = *redis_continue_on_error;
    // On a Lance connection this only follows Select-only, which both forms show.
    let follows_select_only = database_type.is_lance() && *block_all_but_select;
    if !lance {
        profile.enforce_read_only |= *enforce_read_only && !follows_select_only;
        if form == ProfileForm::Inline
            || (profile.auto_wrap_rollback == *auto_wrap_rollback
                && profile.environment == *environment)
        {
            profile.rollback_policy_defaulted = *rollback_policy_defaulted;
        }
    }
    match form {
        ProfileForm::Dialog => profile.statement_timeout_seconds = *statement_timeout_seconds,
        ProfileForm::Inline => {
            if !lance {
                profile.route = route.clone();
                profile.ssh_tunnel = ssh_tunnel.clone();
                profile.tunnel_profile = *tunnel_profile;
                profile.transport = transport.clone();
                profile.confirm_data_changes = *confirm_data_changes;
                profile.allow_unbounded_mutations = *allow_unbounded_mutations;
                profile.production_override = *production_override;
            }
            profile.display_time_zone = display_time_zone.clone();
            profile.redis_entra_user = redis_entra_user.clone();
            // Only the dialog edits a secret manager reference; here a blank
            // password keeps it.
            let same_sign_in = std::mem::discriminant(&profile.authentication)
                == std::mem::discriminant(&source.authentication);
            if same_sign_in
                && let Some(kept) = source.authentication.secret_ref()
                && kept.provider == sqlly_core::SecretProvider::External
                && let Some(slot) = profile.authentication.secret_ref_mut()
                && slot.is_empty_in_memory()
            {
                *slot = kept.clone();
            }
            // Losing the roles here would silently show the whole model again.
            if profile.database_type.is_dax() {
                profile.semantic_model = semantic_model.clone();
            }
            if same_engine {
                profile.ai_may_read_files = *ai_may_read_files;
                profile.redis_key_delimiter = redis_key_delimiter.clone();
                profile.redis_sentinel = redis_sentinel.clone();
                profile.redis_cluster = redis_cluster.clone();
                profile.tls_trust_os_roots = *tls_trust_os_roots;
                profile.tls_direct = *tls_direct;
                profile.clickhouse_native_port = *clickhouse_native_port;
            }
        }
    }
}

/// Always mask `column` (`include`), or never.
pub(crate) fn override_masking(
    masking: &mut sqlly_core::MaskingOverrides,
    column: &str,
    include: bool,
) {
    let (add, remove) = if include {
        (&mut masking.include, &mut masking.exclude)
    } else {
        (&mut masking.exclude, &mut masking.include)
    };
    remove.retain(|rule| rule.pattern != column);
    if !add.iter().any(|rule| rule.pattern == column) {
        add.push(sqlly_core::MaskRule {
            pattern: column.to_string(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
    }
}

/// What is still needed of a connection that is no longer listed.
#[derive(Clone)]
struct Departed {
    name: String,
    server: String,
    database: Option<String>,
    masking: sqlly_core::MaskingOverrides,
}

impl Departed {
    fn new(profile: &ConnectionProfile) -> Self {
        Self {
            name: profile.name.clone(),
            server: profile.server.clone(),
            database: profile.database.clone(),
            masking: profile.masking.clone(),
        }
    }
}

/// A column masked (`include`) or unmasked in a proxied session, and what its
/// connection was then: the credential file can rename or move the entry
/// before the next listing, and both change its id.
struct SessionMask {
    id: Uuid,
    name: String,
    server: String,
    database: Option<String>,
    column: String,
    include: bool,
}

impl SessionMask {
    /// Whether this still holds for `profile`. When only part of it matches,
    /// the column stays masked but is not unmasked.
    fn applies_to(&self, profile: &ConnectionProfile) -> bool {
        let entry = profile.id.0 == self.id;
        let database = profile.server == self.server && profile.database == self.database;
        if self.include {
            entry || profile.name == self.name || database
        } else {
            // The id is a place in the list and a name; what is behind it may
            // be another server now.
            entry && database
        }
    }
}

static PROCESS_STORE: OnceLock<ConnectionStore> = OnceLock::new();

#[cfg(test)]
thread_local! {
    static TEST_STORE: std::cell::Cell<Option<&'static ConnectionStore>> =
        const { std::cell::Cell::new(None) };
}

/// Until dropped, [`ConnectionStore::global`] is another store on this
/// thread: one that a relay proxy filled cannot be shared with other tests.
#[cfg(test)]
pub(crate) struct TestStoreGuard(());

#[cfg(test)]
impl TestStoreGuard {
    pub(crate) fn with(store: ConnectionStore) -> Self {
        TEST_STORE.set(Some(Box::leak(Box::new(store))));
        Self(())
    }
}

#[cfg(test)]
impl Drop for TestStoreGuard {
    fn drop(&mut self) {
        TEST_STORE.set(None);
    }
}

impl ConnectionStore {
    /// Process-wide store — loads `connections.json` once (including password
    /// migration). All UI mutations share this instance.
    pub fn global() -> &'static ConnectionStore {
        #[cfg(test)]
        if let Some(store) = TEST_STORE.get() {
            return store;
        }
        PROCESS_STORE.get_or_init(Self::load_default)
    }

    fn load_default() -> Self {
        #[cfg(not(test))]
        let path = Self::default_path();
        #[cfg(test)]
        let path = crate::test_home().join("SQLLY").join("connections.json");
        let store = Self::from_loaded(path.clone(), Self::load(&path));
        #[cfg(not(target_arch = "wasm32"))]
        {
            let provisioning = sqlly_core::provisioning::load_provisioned_connections(
                path.parent()
                    .map(|dir| dir.join(sqlly_core::provisioning::PROVISIONED_FILE_NAME)),
            );
            for warning in &provisioning.warnings {
                eprintln!("warning: provisioned connections: {warning}");
            }
            store.apply_provisioning(&provisioning);
            for (connection, names) in store.managed_without_entry() {
                eprintln!(
                    "warning: provisioned connection {connection}: no client or project \"{}\", so it has no rules from there",
                    names.join("\", \"")
                );
            }
        }
        store
    }

    /// Add connections from a provisioning file or `SQLLY_CONNECTION_*`
    /// variables (see [`sqlly_core::provisioning`]). They are listed like
    /// saved connections but never persisted; a saved profile with the same
    /// id wins. Skipped entries are kept for [`Self::provisioning_warnings`].
    pub fn apply_provisioning(&self, provisioning: &sqlly_core::provisioning::Provisioning) {
        self.add_provisioned(provisioning.profiles());
        self.provisioning_warnings
            .write()
            .extend(provisioning.warnings.iter().cloned());
        self.provisioning_not_loaded
            .write()
            .extend(provisioning.not_loaded.iter().cloned());
    }

    /// Why a provisioned connection was not loaded, without the warnings
    /// about settings that were only ignored.
    pub fn provisioning_not_loaded(&self) -> Option<String> {
        self.provisioning_not_loaded.read().first().cloned()
    }

    /// Why provisioned connections were skipped at load (one line each,
    /// naming the file or variable and the problem).
    pub fn provisioning_warnings(&self) -> Vec<String> {
        self.provisioning_warnings.read().clone()
    }

    /// What to tell the user about the connections when a window opens.
    pub fn startup_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(error) = self.load_error() {
            warnings.push(crate::localization::format(
                "shell.local_stores.connections_unreadable",
                &[("error", error)],
            ));
        }
        // A broken provisioning entry is skipped, not fatal; say why so
        // an administrator's missing connection is not a silent mystery.
        let skipped = self.provisioning_warnings();
        if !skipped.is_empty() {
            warnings.push(crate::localization::format(
                "shell.local_stores.provisioned_skipped",
                &[("details", skipped.join("\n").as_str())],
            ));
        }
        warnings.extend(readable_password_warning(
            self.list().iter().filter(|p| is_provisioned(p)),
        ));
        let lines = |found: &[(String, Vec<String>)]| {
            let line = |(name, of): &(String, Vec<String>)| format!("{name}: {}", of.join(", "));
            found.iter().map(line).collect::<Vec<_>>().join("\n")
        };
        let added = self.added_groups();
        if !added.is_empty() {
            warnings.push(crate::localization::format(
                "shell.local_stores.groups_added",
                &[("details", &lines(added))],
            ));
        }
        let missing = self.managed_without_entry();
        if !missing.is_empty() {
            warnings.push(crate::localization::format(
                "shell.local_stores.managed_groups_missing",
                &[("details", &lines(&missing))],
            ));
        }
        warnings
    }

    /// Add already-built provisioned profiles; a saved profile with the
    /// same id wins.
    pub fn add_provisioned(&self, profiles: Vec<ConnectionProfile>) {
        let mut guard = self.inner.write();
        for profile in profiles {
            if !guard.profiles.iter().any(|p| p.id == profile.id) {
                guard.profiles.push(profile);
            }
        }
    }

    #[allow(dead_code)]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self::from_loaded(path.clone(), Self::load(&path))
    }

    fn from_loaded(path: PathBuf, loaded: Result<Option<ConnectionStoreData>, String>) -> Self {
        let (mut data, load_error) = match loaded {
            Ok(None) => (ConnectionStoreData::default(), None),
            Ok(Some(data)) => (data, None),
            Err(error) => (ConnectionStoreData::default(), Some(error)),
        };
        Self::ensure_built_in_environments(&mut data);
        if load_error.is_none() {
            Self::migrate_in_memory_sql_passwords(&path, &mut data);
            Self::migrate_version(&path, &mut data);
        }
        let added_groups = if load_error.is_none() {
            Self::add_missing_groups(&path, &mut data)
        } else {
            Vec::new()
        };
        Self {
            inner: RwLock::new(data),
            path,
            load_error,
            proxied: AtomicBool::new(false),
            unsaved: RwLock::new(std::collections::HashSet::new()),
            provisioning_warnings: RwLock::new(Vec::new()),
            provisioning_not_loaded: RwLock::new(Vec::new()),
            edits: Default::default(),
            session_masking: Default::default(),
            departed: Default::default(),
            renamed: Default::default(),
            added_groups,
        }
    }

    /// Why the saved connections file could not be loaded, when it exists but
    /// is unreadable. Saving stays blocked for the session while this is set.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// The saved connections file.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn persist_blocked(&self) -> bool {
        self.load_error.is_some()
    }

    /// Whether the store holds a relay proxy's read-only connection set.
    pub fn is_proxied(&self) -> bool {
        self.proxied.load(Ordering::SeqCst)
    }

    /// Replace every connection and label with the relay proxy's listing and
    /// lock the store: from here on nothing is persisted and every mutator
    /// is a no-op, so the browser can never drift from what the proxy serves.
    /// Health/status notes on the proxied profiles and the columns masked in
    /// this session still update in memory.
    /// Only the browser build has a proxy session to feed it; the desktop
    /// build compiles it for its unit test.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn replace_with_proxied(&self, catalog: &sqlly_core::credential_proxy::ProxyCatalog) {
        fn safety(label: &sqlly_core::credential_proxy::ProxyLabel) -> SafetyFeatures {
            let mut exported = ExportedSafetyFeatures::default();
            label.safety.apply_to(&mut exported);
            import_safety_features(&exported)
        }
        let mut data = ConnectionStoreData {
            version: self.inner.read().version,
            profiles: catalog.profiles.clone(),
            clients: catalog
                .clients
                .iter()
                .map(|l| ClientEntity {
                    id: Uuid::new_v4(),
                    name: l.name.clone(),
                    color_hex: l.color_hex.clone(),
                    image_path: None,
                    safety: safety(l),
                })
                .collect(),
            projects: catalog
                .projects
                .iter()
                .map(|l| ProjectEntity {
                    id: Uuid::new_v4(),
                    name: l.name.clone(),
                    color_hex: l.color_hex.clone(),
                    image_path: None,
                    safety: safety(l),
                })
                .collect(),
            environments: catalog
                .environments
                .iter()
                .map(|l| EnvironmentEntity {
                    id: Uuid::new_v4(),
                    name: l.name.clone(),
                    color_hex: l.color_hex.clone(),
                    image_path: None,
                    safety: safety(l),
                })
                .collect(),
            sql_auth_accounts: Vec::new(),
            server_grouping: self.inner.read().server_grouping,
            tunnel_profiles: Vec::new(),
            groups_checked: true,
        };
        // The built-in environments always exist (Dev/Test/Staging/Production
        // are what the profile `environment` field names); the file's entries
        // override a built-in of the same name and add the rest.
        let mut environments = built_in_environments();
        for env in data.environments.drain(..) {
            match environments
                .iter_mut()
                .find(|e| e.name.eq_ignore_ascii_case(&env.name))
            {
                Some(existing) => {
                    existing.color_hex = env.color_hex.or(existing.color_hex.take());
                    existing.safety = env.safety;
                }
                None => environments.push(env),
            }
        }
        data.environments = environments;
        self.proxied.store(true, Ordering::SeqCst);
        for mask in self.session_masking.read().iter() {
            for profile in &mut data.profiles {
                if mask.applies_to(profile) {
                    override_masking(&mut profile.masking, &mask.column, mask.include);
                }
            }
        }
        let before = std::mem::replace(&mut *self.inner.write(), data);
        let gone = before.profiles.iter().map(|p| (p.id.0, Departed::new(p)));
        self.departed.write().extend(gone);
    }

    /// Seeds the four fixed-UUID built-in environments when a loaded store has
    /// none (e.g. a pre-entity-management `connections.json` that predates the
    /// `environments` field). Mirrors Swift's `ConnectionStoreData.empty`
    /// factory, applied as a post-load normalization so upgrades always see the
    /// built-ins without forcing a rewrite on every launch.
    fn ensure_built_in_environments(data: &mut ConnectionStoreData) {
        if data.environments.is_empty() {
            data.environments = built_in_environments();
        }
    }

    /// Bring a store written by an older version up to [`STORE_VERSION`] and
    /// rewrite it. Profiles carry no tenant-scope settings (those live in
    /// `tenant-scoping.json`, reset by its own migration), and any stray keys
    /// an older or hand-edited file held were already dropped by the typed
    /// load, so the rewrite at the current version is the whole migration.
    fn migrate_version(path: &Path, data: &mut ConnectionStoreData) {
        if data.version >= STORE_VERSION {
            return;
        }
        data.version = STORE_VERSION;
        if let Err(error) = Self::save_to(path, data) {
            eprintln!("warning: failed to save connection store after version migration: {error}");
        }
    }

    /// Once: gives every client and project name in use an entry without
    /// rules, as it had none until now. Returns what was added.
    fn add_missing_groups(
        path: &Path,
        data: &mut ConnectionStoreData,
    ) -> Vec<(String, Vec<String>)> {
        // An older version leaves the field out when it saves, but not the file.
        #[cfg(not(target_arch = "wasm32"))]
        if sqlly_core::groups_checked_file(path).exists() {
            data.groups_checked = true;
        }
        if data.groups_checked {
            return Vec::new();
        }
        let mut added: Vec<(String, Vec<String>)> = Vec::new();
        for at in 0..data.profiles.len() {
            let profile = data.profiles[at].clone();
            let entity = |name: &str| (Uuid::new_v4(), name.trim().to_owned());
            // New ids on every computer: the same one would let an entry
            // without rules replace one with rules when both are synced.
            if let Some(name) = profile.client.as_deref()
                && !name.trim().is_empty()
                && by_name(&data.clients, name).is_none()
            {
                let (id, name) = entity(name);
                added.push((name.clone(), Vec::new()));
                data.clients.push(ClientEntity {
                    id,
                    name,
                    color_hex: None,
                    image_path: None,
                    safety: SafetyFeatures::default(),
                });
            }
            if let Some(name) = profile.project.as_deref()
                && !name.trim().is_empty()
                && by_name(&data.projects, name).is_none()
            {
                let (id, name) = entity(name);
                added.push((name.clone(), Vec::new()));
                data.projects.push(ProjectEntity {
                    id,
                    name,
                    color_hex: None,
                    image_path: None,
                    safety: SafetyFeatures::default(),
                });
            }
        }
        // A client and a project of one name are one line.
        added.sort();
        added.dedup_by(|a, b| same_name(&a.0, &b.0));
        for (name, connections) in &mut added {
            let uses =
                |own: &Option<String>| own.as_deref().is_some_and(|own| same_name(own, name));
            let users = data
                .profiles
                .iter()
                .filter(|p| uses(&p.client) || uses(&p.project));
            connections.extend(users.map(|p| p.name.clone()));
        }
        data.groups_checked = true;
        if let Err(error) = Self::save_to(path, data) {
            eprintln!("warning: failed to save connection store after adding entries: {error}");
        }
        added
    }

    /// Clients and projects that got an entry at this start, each with its
    /// connections.
    pub fn added_groups(&self) -> &[(String, Vec<String>)] {
        &self.added_groups
    }

    /// The client and project names of `profile` that no entry has, not even
    /// under a new name.
    pub fn names_without_entry(&self, profile: &ConnectionProfile) -> Vec<String> {
        let mut profile = profile.clone();
        (profile.client, profile.project) = self.group_names(&profile);
        let data = self.inner.read();
        sqlly_core::names_without_entry(
            &profile,
            &data.clients,
            |e| &e.name,
            &data.projects,
            |e| &e.name,
        )
    }

    /// The managed connections whose client or project has no entry, each with
    /// those names. They get no rules from there and are not restricted.
    pub fn managed_without_entry(&self) -> Vec<(String, Vec<String>)> {
        let mut found = Vec::new();
        for profile in self.list() {
            let names = self.names_without_entry(&profile);
            if profile.provenance.is_managed() && !names.is_empty() {
                found.push((profile.name, names));
            }
        }
        found
    }

    /// The names whose missing entry makes `profile` SELECT only. A managed
    /// connection is left out: its file may name what has no entry.
    pub fn unknown_groups(&self, profile: &ConnectionProfile) -> Vec<String> {
        let checked = self.inner.read().groups_checked;
        if !checked || self.is_proxied() || profile.provenance.is_managed() {
            return Vec::new();
        }
        self.names_without_entry(profile)
    }

    /// Lifts legacy cleartext SQL Login passwords from `connections.json` into
    /// the platform secret store and rewrites the profile to a keychain
    /// account reference.
    ///
    /// Uses `profile.id` as the keyring account UUID whenever it is non-nil
    /// and not already taken by another account or secret slot, so re-seeding
    /// or re-launching a profile with the same id updates its entry in place
    /// instead of minting unbounded orphan entries in the OS keyring.
    fn migrate_in_memory_sql_passwords(path: &Path, data: &mut ConnectionStoreData) {
        let mut migrated = false;
        for idx in 0..data.profiles.len() {
            // A libSQL auth token, PostgreSQL OAuth secret or warehouse secret
            // moves to the keyring the same way, but owns no reusable SQL
            // account.
            let (profile_id, name, username, password) = {
                let profile = &data.profiles[idx];
                let username = match &profile.authentication {
                    AuthenticationType::SqlLogin { username, .. } => Some(username.clone()),
                    AuthenticationType::AuthToken { .. }
                    | AuthenticationType::PostgresOAuth { .. }
                    | AuthenticationType::Warehouse(_) => None,
                    _ => continue,
                };
                let Some(secret_ref) = profile.authentication.secret_ref() else {
                    continue;
                };
                if secret_ref.provider != SecretProvider::InMemory || secret_ref.key.is_empty() {
                    continue;
                }
                (
                    profile.id.0,
                    profile.name.clone(),
                    username,
                    secret_ref.key.clone(),
                )
            };
            let stored = if !profile_id.is_nil()
                && !is_secret_id_taken_for_auth(data, profile_id, None)
            {
                crate::sql_credentials::store_password(profile_id, &password).map(|()| profile_id)
            } else {
                crate::sql_credentials::migrate_legacy_password(&password)
            };
            match stored {
                Ok(account_id) => {
                    if let Some(secret_ref) = data.profiles[idx].authentication.secret_ref_mut() {
                        secret_ref.provider = SecretProvider::MacOsKeychain;
                        secret_ref.key = account_id.to_string();
                    }
                    if let Some(username) = username {
                        let account = SqlAuthAccount {
                            id: account_id,
                            name,
                            username,
                        };
                        if !data
                            .sql_auth_accounts
                            .iter()
                            .any(|existing| existing.id == account_id)
                        {
                            data.sql_auth_accounts.push(account);
                        }
                    }
                    migrated = true;
                }
                Err(error) => {
                    eprintln!(
                        "warning: failed to migrate SQL password to keychain for \
                         connection \"{}\": {error}",
                        data.profiles[idx].name
                    );
                }
            }
        }
        if migrated && let Err(error) = Self::save_to(path, data) {
            eprintln!("warning: failed to save connection store after password migration: {error}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn default_path() -> PathBuf {
        if let Some(support) = dirs::config_dir() {
            support.join("SQLLY").join("connections.json")
        } else {
            PathBuf::from("connections.json")
        }
    }

    /// Browser build: nominal path only — load/save use localStorage.
    #[cfg(target_arch = "wasm32")]
    fn default_path() -> PathBuf {
        PathBuf::from("connections.json")
    }

    /// Missing file → `Ok(None)`; valid JSON → `Ok(Some)`; unreadable or invalid → `Err`.
    fn load(path: &Path) -> Result<Option<ConnectionStoreData>, String> {
        fn invalid_json(error: serde_json::Error) -> String {
            crate::localization::format(
                "connections.store.invalid_json",
                &[("error", &error.to_string())],
            )
        }
        #[cfg(target_arch = "wasm32")]
        return {
            let _ = path;
            match crate::host_storage::load_text(
                crate::host_storage::StorageArea::Config,
                "connections.json",
            ) {
                None => Ok(None),
                Some(text) => serde_json::from_str(&text).map(Some).map_err(invalid_json),
            }
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(error) => {
                    return Err(crate::localization::format(
                        "connections.store.read_failed",
                        &[("error", &error.to_string())],
                    ));
                }
            };
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(invalid_json)
        }
    }

    fn save_to(path: &Path, data: &ConnectionStoreData) -> Result<(), String> {
        #[cfg(target_arch = "wasm32")]
        return {
            let _ = path;
            let text = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
            crate::host_storage::store_text(
                crate::host_storage::StorageArea::Config,
                "connections.json",
                &text,
            )
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            let bytes = serde_json::to_vec_pretty(data).map_err(|e| e.to_string())?;
            crate::fs_safe::write_atomic(path, &bytes).map_err(|e| e.to_string())?;
            let checked = sqlly_core::groups_checked_file(path);
            if data.groups_checked
                && !checked.exists()
                && let Err(error) = std::fs::write(&checked, "")
            {
                eprintln!("warning: failed to write {}: {error}", checked.display());
            }
            Ok(())
        }
    }

    fn persist(&self) {
        if self.persist_blocked() || self.is_proxied() {
            return;
        }
        let mut data = self.inner.read().clone();
        // Provisioned connections are rebuilt from their file / environment
        // on every launch and never written to the user's saved store, and
        // session-only connections (whose password may sit in memory) are
        // never written at all.
        let unsaved = self.unsaved.read();
        data.profiles
            .retain(|p| !is_provisioned(p) && !unsaved.contains(&p.id.0));
        drop(unsaved);
        if let Err(e) = Self::save_to(&self.path, &data) {
            eprintln!("warning: failed to save connection store: {e}");
        }
    }

    /// Everything iCloud sync may read: the saved connections and labels,
    /// without provisioned profiles (they are never saved). `None` while the
    /// store must not be written (its file was unreadable at launch, or a
    /// relay proxy owns it this session), so sync leaves it alone entirely.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn sync_snapshot(&self) -> Option<ConnectionStoreData> {
        if self.persist_blocked() || self.is_proxied() {
            return None;
        }
        let mut data = self.inner.read().clone();
        // Session-only connections (opened from a URL) never leave this Mac.
        let unsaved = self.unsaved.read();
        data.profiles
            .retain(|p| !is_provisioned(p) && !unsaved.contains(&p.id.0));
        drop(unsaved);
        Some(data)
    }

    /// Applies iCloud sync's changes in one write and one save. `change`
    /// returns the connections it wrote: they came with the names they have
    /// now. Returns the ones that followed a new client or project name here
    /// and that no other computer knows of, or `None` (changing nothing) while
    /// the store must not be written.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn apply_sync(
        &self,
        change: impl FnOnce(&mut ConnectionStoreData) -> Vec<Uuid>,
    ) -> Option<Vec<Uuid>> {
        if self.persist_blocked() || self.is_proxied() {
            return None;
        }
        let mut guard = self.inner.write();
        let before = guard.clone();
        let delivered = change(&mut guard);
        let followed = carry_new_names(&before, &mut guard, &delivered);
        // A connection has a fixed environment and not a name, so the entry
        // that is used here keeps its name and is not deleted.
        let missing = |p: &ConnectionProfile| {
            let of = |data: &ConnectionStoreData| {
                let entity = p.environment.find_entity(&data.environments, |e| &e.name);
                entity.cloned()
            };
            of(&guard).is_none().then(|| of(&before)).flatten()
        };
        let missing: Vec<EnvironmentEntity> = guard.profiles.iter().filter_map(missing).collect();
        for old in missing {
            match guard.environments.iter_mut().find(|e| e.id == old.id) {
                Some(entity) => entity.name = old.name,
                None => guard.environments.push(old),
            }
        }
        self.remember_renames(&before, &guard);
        for old in &before.profiles {
            let new = guard.profiles.iter().find(|p| p.id == old.id);
            self.note_edit(old, new);
        }
        drop(guard);
        self.persist();
        Some(followed)
    }

    /// Count an edit when `new` is more than `old` with other notes on it.
    fn note_edit(&self, old: &ConnectionProfile, new: Option<&ConnectionProfile>) {
        if new.is_some_and(|new| edited_part(new) == edited_part(old)) {
            return;
        }
        let mut edits = self.edits.write();
        let entry = edits.entry(old.id.0).or_default();
        entry.count += 1;
        entry.was_database = old.database.clone();
    }

    /// Grows each time the connection is edited or removed.
    pub fn edit_count(&self, id: Uuid) -> u64 {
        self.edits.read().get(&id).map_or(0, |edits| edits.count)
    }

    /// The database the connection named before its latest edit.
    pub fn database_before_edit(&self, id: Uuid) -> Option<String> {
        self.edits
            .read()
            .get(&id)
            .and_then(|edits| edits.was_database.clone())
    }

    /// The engine of the connections called `server` or to it, when they agree.
    pub fn engine_of(&self, server: &str) -> Option<sqlly_core::DatabaseType> {
        let mut engines = self
            .list()
            .into_iter()
            .filter(|own| own.server == server || own.name == server)
            .map(|own| own.database_type);
        let first = engines.next()?;
        engines.all(|other| other == first).then_some(first)
    }

    pub fn list(&self) -> Vec<ConnectionProfile> {
        self.inner.read().profiles.clone()
    }

    /// Changes when a mask is added to or taken off any connection. Cheap
    /// enough to ask for before each frame.
    pub fn masking_mark(&self) -> u64 {
        use std::hash::{DefaultHasher, Hash as _, Hasher as _};
        let mut mark = DefaultHasher::new();
        for profile in &self.inner.read().profiles {
            for rule in &profile.masking.include {
                rule.pattern.hash(&mut mark);
                std::mem::discriminant(&rule.scope).hash(&mut mark);
            }
        }
        self.provisioning_not_loaded.read().len().hash(&mut mark);
        mark.finish()
    }

    pub fn get(&self, id: Uuid) -> Option<ConnectionProfile> {
        self.inner
            .read()
            .profiles
            .iter()
            .find(|p| p.id.0 == id)
            .cloned()
    }

    pub fn add(&self, mut profile: ConnectionProfile) {
        if self.is_proxied() {
            return;
        }
        if profile.id.0 == Uuid::nil() {
            profile.id = ConnectionId::new();
        }
        self.use_new_names(&mut profile);
        self.inner.write().profiles.push(profile);
        self.persist();
    }

    /// Add `profile` for this session only: it is listed and connectable like
    /// any other connection but never written to the saved connections file,
    /// so a password it holds in memory never reaches disk.
    pub fn add_unsaved(&self, mut profile: ConnectionProfile) {
        if self.is_proxied() {
            return;
        }
        if profile.id.0 == Uuid::nil() {
            profile.id = ConnectionId::new();
        }
        self.unsaved.write().insert(profile.id.0);
        self.inner.write().profiles.push(profile);
    }

    /// Edit (`Some`) or delete (`None`) a connection without saving anything,
    /// so a test never writes the connections file.
    #[cfg(test)]
    pub fn change_in_memory(&self, id: Uuid, profile: Option<ConnectionProfile>) {
        let mut guard = self.inner.write();
        guard.profiles.retain(|p| p.id.0 != id);
        guard.profiles.extend(profile);
    }

    /// Whether `id` was added with [`Self::add_unsaved`].
    #[cfg(test)]
    pub fn is_unsaved(&self, id: Uuid) -> bool {
        self.unsaved.read().contains(&id)
    }

    /// Keep a session-only connection: the user saved it in the editor, so
    /// it now persists like any other (its password has gone to the keyring
    /// through the editor, not through this store).
    /// A profile still holding an in-memory secret (the URL's password)
    /// stays session-only, so that secret never reaches the file.
    pub fn keep_unsaved(&self, id: Uuid) {
        let profile = self.get(id);
        // A team server's connection works only while signed in to it.
        if profile
            .as_ref()
            .is_some_and(|p| p.provenance == sqlly_core::ConnectionProvenance::Proxied)
        {
            return;
        }
        let holds_inline_secret = profile.is_some_and(|p| {
            p.authentication
                .secret_ref()
                .is_some_and(|r| r.provider == SecretProvider::InMemory && !r.key.is_empty())
        });
        if !holds_inline_secret && self.unsaved.write().remove(&id) {
            self.persist();
        }
    }

    /// Insert `profile` directly after the profile `anchor`, so a duplicate
    /// lands beside its original in every list that keeps store order.
    /// Falls back to appending when `anchor` is no longer in the store.
    pub fn add_after(&self, anchor: Uuid, mut profile: ConnectionProfile) {
        if self.is_proxied() {
            return;
        }
        if profile.id.0 == Uuid::nil() {
            profile.id = ConnectionId::new();
        }
        self.use_new_names(&mut profile);
        {
            let mut guard = self.inner.write();
            match guard.profiles.iter().position(|p| p.id.0 == anchor) {
                Some(index) => guard.profiles.insert(index + 1, profile),
                None => guard.profiles.push(profile),
            }
        }
        self.persist();
    }

    pub fn update(&self, id: Uuid, mut profile: ConnectionProfile) {
        if self.is_proxied() {
            return;
        }
        self.use_new_names(&mut profile);
        let mut guard = self.inner.write();
        if let Some(existing) = guard.profiles.iter_mut().find(|p| p.id.0 == id) {
            // A provisioned connection stays provisioned (and so unsaved):
            // in-session tweaks such as masking apply until the app quits.
            let provisioned = is_provisioned(existing);
            self.note_edit(existing, Some(&profile));
            *existing = profile;
            if provisioned {
                existing.provenance = sqlly_core::ConnectionProvenance::Provisioned;
            }
        }
        drop(guard);
        self.persist();
    }

    /// Always mask `column` of a connection (`include`), or never, and change
    /// nothing else about it. A proxied or provisioned connection keeps this
    /// for the session. Returns its masking, or `None` when it is not listed.
    pub fn override_masking(
        &self,
        id: Uuid,
        column: &str,
        include: bool,
    ) -> Option<sqlly_core::MaskingOverrides> {
        let mut guard = self.inner.write();
        let existing = guard.profiles.iter_mut().find(|p| p.id.0 == id)?;
        let mut changed = existing.clone();
        override_masking(&mut changed.masking, column, include);
        self.note_edit(existing, Some(&changed));
        *existing = changed;
        let masking = existing.masking.clone();
        if self.is_proxied() {
            self.session_masking.write().push(SessionMask {
                id,
                name: existing.name.clone(),
                server: existing.server.clone(),
                database: existing.database.clone(),
                column: column.to_string(),
                include,
            });
        }
        drop(guard);
        self.persist();
        Some(masking)
    }

    /// [`Self::masking`], or what it was when the connection went away and
    /// what is masked by now on another one to the same database: a renamed
    /// entry of a credential file is a new connection.
    pub fn last_masking(&self, id: Uuid) -> Option<sqlly_core::MaskingOverrides> {
        if let Some(masking) = self.masking(id) {
            return Some(masking);
        }
        let gone = self.departed.read().get(&id).cloned()?;
        let mut masking = gone.masking;
        for profile in &self.inner.read().profiles {
            if profile.server == gone.server && profile.database == gone.database {
                masking.include.extend(profile.masking.include.clone());
            }
        }
        // Masked by either means masked.
        let included = masking.include.clone();
        masking.exclude.retain(|rule| !included.contains(rule));
        Some(masking)
    }

    /// The masks saved on a connection now, whatever an older copy of its
    /// profile says. `None` when it is not listed.
    pub fn masking(&self, id: Uuid) -> Option<sqlly_core::MaskingOverrides> {
        let guard = self.inner.read();
        let profile = guard.profiles.iter().find(|p| p.id.0 == id)?;
        Some(profile.masking.clone())
    }

    /// `held` with the safety settings its connection has now. How it connects
    /// stays as held: a connected profile carries its token and its tunnel.
    /// `None` if the saved connection is gone or leads elsewhere by now. One
    /// that was never saved stays as it is.
    pub fn current(&self, held: &ConnectionProfile) -> Option<ConnectionProfile> {
        let Some(saved) = self.get(held.id.0) else {
            let deleted = self.departed.read().contains_key(&held.id.0);
            return (!deleted).then(|| held.clone());
        };
        if !self.leads_to_the_same(held, &saved) {
            return None;
        }
        Some(ConnectionProfile {
            require_approved_changes: saved.require_approved_changes,
            ai_may_read_files: saved.ai_may_read_files,
            block_all_but_select: saved.block_all_but_select,
            enforce_read_only: held.enforce_read_only || saved.enforce_read_only,
            auto_wrap_rollback: saved.auto_wrap_rollback,
            production_override: saved.production_override,
            client: saved.client,
            project: saved.project,
            environment: saved.environment,
            ..held.clone()
        })
    }

    fn leads_to_the_same(&self, held: &ConnectionProfile, saved: &ConnectionProfile) -> bool {
        use crate::service_router::relay_way;
        let named = match saved.tunnel_profile {
            Some(id) => match self.tunnel_profile(id) {
                Some(tunnel) => Some(tunnel.chain),
                None => return false,
            },
            None => None,
        };
        // `held` has its saved tunnel filled in, as it was then. A connected
        // profile has its passwords loaded as well: those are not the way.
        let way = named.unwrap_or_else(|| saved.inline_transport());
        // A SQLite file without a server is named by the database.
        let same_file = !held.server.trim().is_empty() || held.database == saved.database;
        hops_text(&held.inline_transport()) == hops_text(&way)
            && same_file
            && (held.tunnel_profile.is_none() || held.tunnel_profile == saved.tunnel_profile)
            && relay_way(held) == relay_way(saved)
            && held.database_type == saved.database_type
            && held.server.trim() == saved.server.trim()
            && held.port == saved.port
    }

    /// `profile` with its masks as saved now.
    pub fn with_current_masking(&self, mut profile: ConnectionProfile) -> ConnectionProfile {
        if let Some(masking) = self.masking(profile.id.0) {
            profile.masking = masking;
        }
        profile
    }

    /// The masks for values of an unknown connection: those of every
    /// connection. Nothing is exempt, since it could be another's exemption.
    pub fn masking_of_any(&self) -> sqlly_core::MaskingOverrides {
        let mut any = sqlly_core::MaskingOverrides::default();
        for profile in &self.inner.read().profiles {
            for rule in &profile.masking.include {
                if !any.include.contains(rule) {
                    any.include.push(rule.clone());
                }
            }
        }
        any
    }

    /// Persist a successful connection test without rewriting any connection
    /// fields (and, in particular, without ever hydrating a secret into the
    /// JSON-backed profile).
    pub fn record_test_success(&self, id: Uuid, now: DateTime<Utc>) -> bool {
        self.update_status(id, |status| status.record_test_success(now))
    }

    /// Persist a successful live connection. The core status object treats a
    /// real connection as stronger evidence than a standalone test.
    pub fn record_connected(&self, id: Uuid, now: DateTime<Utc>) -> bool {
        self.update_status(id, |status| status.record_connected(now))
    }

    /// Persist a bounded, secret-redacted failure summary for a saved profile.
    pub fn record_failure(&self, id: Uuid, now: DateTime<Utc>, summary: impl Into<String>) -> bool {
        let summary = summary.into();
        self.update_status(id, |status| status.record_failure(now, summary))
    }

    /// [`Self::record_failure`] for a presentation message: keyed messages
    /// keep their key and arguments so health views render them in the
    /// active language. Safe off the UI thread.
    pub fn record_failure_message(
        &self,
        id: Uuid,
        now: DateTime<Utc>,
        message: &sqlly_core::DisplayMessage,
    ) -> bool {
        self.update_status(id, |status| status.record_failure_message(now, message))
    }

    /// Persist the favorite star without rewriting any other profile field.
    pub fn set_favorite(&self, id: Uuid, favorite: bool) -> bool {
        let mut guard = self.inner.write();
        let Some(profile) = guard.profiles.iter_mut().find(|profile| profile.id.0 == id) else {
            return false;
        };
        profile.favorite = favorite;
        drop(guard);
        self.persist();
        true
    }

    /// Persist the flavor an Auto-detect Redis profile's server announced.
    /// Only touches profiles that still have Auto-detect on, and only
    /// `database_type`; returns whether anything changed.
    pub fn set_detected_engine(&self, id: Uuid, engine: sqlly_core::DatabaseType) -> bool {
        if self.is_proxied() {
            return false;
        }
        let mut guard = self.inner.write();
        let Some(profile) = guard.profiles.iter_mut().find(|profile| profile.id.0 == id) else {
            return false;
        };
        if !profile.engine_auto_detect || profile.database_type == engine {
            return false;
        }
        profile.database_type = engine;
        drop(guard);
        self.persist();
        true
    }

    fn update_status(
        &self,
        id: Uuid,
        update: impl FnOnce(&mut sqlly_core::ConnectionStatus),
    ) -> bool {
        let mut guard = self.inner.write();
        let Some(profile) = guard.profiles.iter_mut().find(|profile| profile.id.0 == id) else {
            return false;
        };
        update(&mut profile.status);
        drop(guard);
        self.persist();
        true
    }

    /// What a connection deleted since the start was called.
    pub fn name_of_deleted(&self, id: Uuid) -> Option<String> {
        self.departed.read().get(&id).map(|gone| gone.name.clone())
    }

    pub fn remove(&self, id: Uuid) {
        if self.is_proxied() {
            return;
        }
        let mut guard = self.inner.write();
        if let Some(gone) = guard.profiles.iter().find(|p| p.id.0 == id) {
            self.departed.write().insert(id, Departed::new(gone));
            self.note_edit(gone, None);
        }
        guard.profiles.retain(|p| p.id.0 != id);
        drop(guard);
        self.persist();
    }

    /// Pick a deterministic keyring secret id for `profile_id`'s primary auth
    /// secret: `profile_id` itself whenever it is non-nil and not already
    /// claimed by another profile, tunnel profile, non-auth secret slot, or
    /// unrelated `SqlAuthAccount`; otherwise a fresh random UUID.
    pub fn preferred_auth_secret_id(&self, profile_id: Uuid) -> Uuid {
        if profile_id.is_nil() {
            return Uuid::new_v4();
        }
        let guard = self.inner.read();
        if is_secret_id_taken_for_auth(&guard, profile_id, Some(profile_id)) {
            Uuid::new_v4()
        } else {
            profile_id
        }
    }

    /// Whether any other saved profile (excluding `exclude_profile_id`) or any
    /// saved tunnel profile references `secret_id` in the OS keyring.
    pub fn is_keychain_secret_referenced_by_other(
        &self,
        secret_id: Uuid,
        exclude_profile_id: Option<Uuid>,
    ) -> bool {
        let guard = self.inner.read();
        is_secret_id_referenced_in_store(&guard, secret_id, exclude_profile_id)
    }

    /// Delete every OS-keyring secret (and matching `SqlAuthAccount` entry)
    /// that `previous` referenced and `current` no longer references, provided
    /// no other profile or tunnel profile in this store still references it.
    pub fn cleanup_orphaned_secrets(
        &self,
        previous: &ConnectionProfile,
        current: Option<&ConnectionProfile>,
    ) {
        let old_ids = profile_keychain_secret_ids(previous);
        let kept_ids = current.map(profile_keychain_secret_ids).unwrap_or_default();
        let exclude_id = Some(previous.id.0);

        let mut removed_account = false;
        for secret_id in old_ids {
            if kept_ids.contains(&secret_id) {
                continue;
            }
            if self.is_keychain_secret_referenced_by_other(secret_id, exclude_id) {
                continue;
            }
            let _ = crate::sql_credentials::delete_password(secret_id);
            let mut guard = self.inner.write();
            let before = guard.sql_auth_accounts.len();
            guard
                .sql_auth_accounts
                .retain(|account| account.id != secret_id);
            if guard.sql_auth_accounts.len() != before {
                removed_account = true;
            }
        }
        if removed_account {
            self.persist();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let was_pg_oauth = previous.authentication.is_pg_oauth_device_flow();
            let still_pg_oauth =
                current.is_some_and(|profile| profile.authentication.is_pg_oauth_device_flow());
            if was_pg_oauth && !still_pg_oauth {
                crate::pg_oauth_token::forget(previous.id.0);
            }
        }
    }

    /// Remove profile `id` from the store and delete every OS-keyring secret
    /// (and matching `SqlAuthAccount` metadata) referenced exclusively by it,
    /// leaving shared SQL auth accounts and shared tunnel secrets intact.
    pub fn remove_with_secrets(&self, id: Uuid) -> Option<ConnectionProfile> {
        if self.is_proxied() {
            return None;
        }
        let removed = self.get(id)?;
        self.remove(id);
        self.cleanup_orphaned_secrets(&removed, None);
        // Drop any cached PostgreSQL OAuth sign-in token even if the profile's
        // auth mode changed earlier without clearing it.
        #[cfg(not(target_arch = "wasm32"))]
        crate::pg_oauth_token::forget(id);
        Some(removed)
    }

    // ---- Entity management (clients / projects / environments) ----

    pub fn clients(&self) -> Vec<ClientEntity> {
        self.inner.read().clients.clone()
    }

    pub fn projects(&self) -> Vec<ProjectEntity> {
        self.inner.read().projects.clone()
    }

    pub fn environments(&self) -> Vec<EnvironmentEntity> {
        self.inner.read().environments.clone()
    }

    /// The client called `name`, or called so until it was renamed.
    pub fn client_called(&self, name: &str) -> Option<ClientEntity> {
        let data = self.inner.read();
        let name = self.new_name(&data, GroupKind::Client, name)?;
        by_name(&data.clients, &name).cloned()
    }

    /// The project called `name`, or called so until it was renamed.
    pub fn project_called(&self, name: &str) -> Option<ProjectEntity> {
        let data = self.inner.read();
        let name = self.new_name(&data, GroupKind::Project, name)?;
        by_name(&data.projects, &name).cloned()
    }

    /// Names and rules of everything a connection with this client, project and
    /// environment belongs to. All of them count, also two of the same name.
    pub fn inherited_rules(
        &self,
        client: Option<&str>,
        project: Option<&str>,
        environment: sqlly_core::connection::ConnectionEnvironment,
    ) -> Vec<(String, SafetyFeatures)> {
        fn rules<T: IdentifiableEntity>(entities: Vec<&T>) -> Vec<(String, SafetyFeatures)> {
            let rule = |e: &T| (e.group_name().to_owned(), e.rules().clone());
            entities.into_iter().map(rule).collect()
        }
        let data = self.inner.read();
        let now = |group, name: Option<&str>| self.new_name(&data, group, name?);
        let client = now(GroupKind::Client, client);
        let project = now(GroupKind::Project, project);
        [
            rules(all_named(&data.clients, client.as_deref())),
            rules(all_named(&data.projects, project.as_deref())),
            rules(environment.find_entities(&data.environments, |e| &e.name)),
        ]
        .concat()
    }

    /// Gives `profile` the names its client and project have by now.
    pub fn use_new_names(&self, profile: &mut ConnectionProfile) {
        let data = self.inner.read();
        (profile.client, profile.project) = self.names_now(&data, profile);
    }

    /// For a form that was filled from `opened`: a client or project that was
    /// not changed in it stays the one that the saved connection `id` has.
    pub fn keep_groups(
        &self,
        profile: &mut ConnectionProfile,
        opened: (Option<&str>, Option<&str>),
        id: Uuid,
    ) {
        let Some(saved) = self.get(id) else {
            return;
        };
        let same = |now: &Option<String>, then: Option<&str>| {
            same_name(now.as_deref().unwrap_or_default(), then.unwrap_or_default())
        };
        if same(&profile.client, opened.0) {
            profile.client = saved.client;
        }
        if same(&profile.project, opened.1) {
            profile.project = saved.project;
        }
    }

    /// The names the client and project have by now to which an open copy of a
    /// connection belongs. A name that never had an entry stays.
    pub fn group_names(&self, profile: &ConnectionProfile) -> (Option<String>, Option<String>) {
        let data = self.inner.read();
        let (mut client, mut project) = self.names_now(&data, profile);
        // Something else can have the old name since. The saved connection
        // went along with the rename.
        if let Some(saved) = data.profiles.iter().find(|p| p.id == profile.id) {
            let renamed = self.renamed.read();
            let left = |group: GroupKind, name: &Option<String>| {
                let from = |r: &Renamed| name.as_deref().is_some_and(|n| same_name(n, &r.from));
                renamed.iter().any(|r| r.group == group && from(r))
            };
            if left(GroupKind::Client, &profile.client) {
                client.clone_from(&saved.client);
            }
            if left(GroupKind::Project, &profile.project) {
                project.clone_from(&saved.project);
            }
        }
        (client, project)
    }

    fn names_now(
        &self,
        data: &ConnectionStoreData,
        profile: &ConnectionProfile,
    ) -> (Option<String>, Option<String>) {
        let now = |group: GroupKind, name: &Option<String>| {
            let name = name.as_deref()?;
            let new = (!group.has(data, name)).then(|| self.new_name(data, group, name));
            Some(new.flatten().unwrap_or_else(|| name.to_owned()))
        };
        (
            now(GroupKind::Client, &profile.client),
            now(GroupKind::Project, &profile.project),
        )
    }

    /// The name in `data` of what is or was called `name`, if there is one.
    fn new_name(&self, data: &ConnectionStoreData, group: GroupKind, name: &str) -> Option<String> {
        let renamed = self.renamed.read();
        let mut name = name.trim();
        // One step each at most, so names passed around in a circle end.
        for _ in 0..=renamed.len() {
            if group.has(data, name) {
                return Some(name.to_owned());
            }
            let step = renamed
                .iter()
                .find(|r| r.group == group && r.from.eq_ignore_ascii_case(name))?;
            name = &step.to;
        }
        None
    }

    fn remember_renames(&self, before: &ConnectionStoreData, now: &ConnectionStoreData) {
        let clients = renames(&before.clients, &now.clients);
        let projects = renames(&before.projects, &now.projects);
        let mut renamed = self.renamed.write();
        for (group, names) in [(GroupKind::Client, clients), (GroupKind::Project, projects)] {
            for (from, to) in names {
                renamed.retain(|r| r.group != group || !r.from.eq_ignore_ascii_case(&from));
                renamed.push(Renamed { group, from, to });
            }
        }
    }

    /// Changes the clients, projects or environments and saves once, new names
    /// in the connections included. If a connection would then have no entry or
    /// other rules, nothing changes; returns the names of those connections.
    fn change_groups(&self, change: impl FnOnce(&mut ConnectionStoreData)) -> Vec<String> {
        let mut guard = self.inner.write();
        let mut data = guard.clone();
        change(&mut data);
        carry_new_names(&guard, &mut data, &[]);
        let lost: Vec<String> = guard
            .profiles
            .iter()
            .zip(&data.profiles)
            .filter(|(old, new)| {
                let (had, has) = (groups_of(&guard, old), groups_of(&data, new));
                // Rules that were edited just now are meant to change.
                let rules = |ids: &[Uuid]| rules_of(ids, [&data, &*guard]);
                had.iter().zip(&has).any(|(had, has)| {
                    !had.is_empty() && (has.is_empty() || rules(had) != rules(has))
                })
            })
            .map(|(profile, _)| profile.name.clone())
            .collect();
        if lost.is_empty() {
            self.remember_renames(&guard, &data);
            *guard = data;
            drop(guard);
            self.persist();
        }
        lost
    }

    fn save_group<T: IdentifiableEntity>(
        &self,
        entity: T,
        list: fn(&mut ConnectionStoreData) -> &mut Vec<T>,
    ) -> Option<GroupRefusal> {
        if self.is_proxied() {
            return None;
        }
        let mut taken = false;
        let lost = self.change_groups(|data| {
            let entities = list(data);
            taken = entities.iter().any(|e| {
                e.entity_id() != entity.entity_id()
                    && same_name(e.group_name(), entity.group_name())
            });
            upsert_by_id(entities, entity);
        });
        match (lost.is_empty(), taken) {
            (true, _) => None,
            (false, true) => Some(GroupRefusal::NameTaken),
            (false, false) => Some(GroupRefusal::NameFixed(lost)),
        }
    }

    fn remove_group(&self, remove: impl FnOnce(&mut ConnectionStoreData)) -> Option<GroupRefusal> {
        if self.is_proxied() {
            return None;
        }
        let users = self.change_groups(remove);
        (!users.is_empty()).then_some(GroupRefusal::InUse(users))
    }

    pub fn sql_auth_accounts(&self) -> Vec<SqlAuthAccount> {
        self.inner.read().sql_auth_accounts.clone()
    }

    pub fn upsert_sql_auth_account(&self, account: SqlAuthAccount) {
        let mut guard = self.inner.write();
        if let Some(existing) = guard
            .sql_auth_accounts
            .iter_mut()
            .find(|existing| existing.id == account.id)
        {
            *existing = account;
        } else {
            guard.sql_auth_accounts.push(account);
        }
        drop(guard);
        self.persist();
    }

    pub fn remove_sql_auth_account(&self, id: Uuid) {
        self.inner
            .write()
            .sql_auth_accounts
            .retain(|account| account.id != id);
        self.persist();
    }

    pub fn server_grouping(&self) -> ServerGroupingMode {
        self.inner.read().server_grouping
    }

    pub fn set_server_grouping(&self, mode: ServerGroupingMode) {
        self.inner.write().server_grouping = mode;
        self.persist();
    }

    /// Upserts a client entity by id (replace if present, else append). Its
    /// connections follow a new name. A refusal changes nothing.
    pub fn upsert_client(&self, entity: ClientEntity) -> Option<GroupRefusal> {
        self.save_group(entity, |data| &mut data.clients)
    }

    /// Changes nothing while connections belong to it.
    pub fn remove_client(&self, id: Uuid) -> Option<GroupRefusal> {
        self.remove_group(|data| data.clients.retain(|e| e.id != id))
    }

    pub fn upsert_project(&self, entity: ProjectEntity) -> Option<GroupRefusal> {
        self.save_group(entity, |data| &mut data.projects)
    }

    /// Changes nothing while connections belong to it.
    pub fn remove_project(&self, id: Uuid) -> Option<GroupRefusal> {
        self.remove_group(|data| data.projects.retain(|e| e.id != id))
    }

    pub fn upsert_environment(&self, entity: EnvironmentEntity) -> Option<GroupRefusal> {
        self.save_group(entity, |data| &mut data.environments)
    }

    /// Changes nothing while connections belong to it.
    pub fn remove_environment(&self, id: Uuid) -> Option<GroupRefusal> {
        self.remove_group(|data| data.environments.retain(|e| e.id != id))
    }

    pub fn tunnel_profiles(&self) -> Vec<TunnelProfile> {
        self.inner.read().tunnel_profiles.clone()
    }

    pub fn tunnel_profile(&self, id: TunnelProfileId) -> Option<TunnelProfile> {
        self.inner
            .read()
            .tunnel_profiles
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    pub fn upsert_tunnel_profile(&self, profile: TunnelProfile) {
        let mut guard = self.inner.write();
        if let Some(existing) = guard
            .tunnel_profiles
            .iter_mut()
            .find(|p| p.id == profile.id)
        {
            *existing = profile;
        } else {
            guard.tunnel_profiles.push(profile);
        }
        drop(guard);
        self.persist();
    }

    /// Removes a tunnel profile and clears dangling references on connections.
    /// Returns how many connections referenced the profile.
    pub fn remove_tunnel_profile(&self, id: TunnelProfileId) -> usize {
        let mut guard = self.inner.write();
        guard.tunnel_profiles.retain(|p| p.id != id);
        let mut cleared = 0usize;
        for profile in &mut guard.profiles {
            if profile.tunnel_profile == Some(id) {
                profile.tunnel_profile = None;
                cleared += 1;
            }
        }
        drop(guard);
        self.persist();
        cleared
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_sql_login(
        name: impl Into<String>,
        server: impl Into<String>,
        port: u16,
        database: Option<String>,
        username: impl Into<String>,
        password: impl Into<String>,
        encrypt: bool,
        trust_certificate: bool,
    ) -> ConnectionProfile {
        let username: String = username.into();
        let secret_ref = SecretRef {
            provider: SecretProvider::InMemory,
            key: password.into(),
        };
        ConnectionProfile {
            id: ConnectionId::new(),
            name: name.into(),
            server: server.into(),
            port,
            database,
            database_type: Default::default(),
            environment: Default::default(),
            client: None,
            project: None,
            authentication: AuthenticationType::SqlLogin {
                username,
                secret_ref,
            },
            encrypt,
            trust_server_certificate: trust_certificate,
            tls_mode: sqlly_core::TlsMode::Legacy,
            tls_ca_file: None,
            tls_client_cert_file: None,
            tls_client_key_file: None,
            timeout_seconds: 30,
            statement_timeout_seconds: None,
            application_name: "SQLLY".to_string(),
            auto_wrap_rollback: false,
            block_all_but_select: false,
            require_approved_changes: false,
            ai_may_read_files: false,
            confirm_data_changes: false,
            allow_unbounded_mutations: true,
            confirm_redis_flush_commands: true,
            redis_continue_on_error: false,
            production_override: None,
            rollback_policy_defaulted: false,
            entra_account: None,
            runtime_entra_access_token: None,
            runtime_cloud_iam_token: None,
            runtime_database_user: None,
            enforce_read_only: false,
            provenance: Default::default(),
            status: Default::default(),
            route: Default::default(),
            ssh_tunnel: None,
            tunnel_profile: None,
            transport: TransportChain::default(),
            favorite: false,
            startup_sql: None,
            notes: None,
            redis_key_delimiter: None,
            redis_sentinel: None,
            redis_cluster: None,
            engine_auto_detect: false,
            redis_db_aliases: Default::default(),
            redis_visible_databases: None,
            redis_entra_user: None,
            clickhouse_native_port: None,
            hidden_schemas: Default::default(),
            display_time_zone: None,
            lance_remote: None,
            warehouse: None,
            semantic_model: None,
            oracle_options: None,
            masking: sqlly_core::MaskingOverrides::default(),
            tls_trust_os_roots: false,
            tls_direct: false,
        }
    }

    /// Lets everything that connects look up saved tunnels in this store.
    pub fn install_tunnel_resolver() {
        sqlly_core::saved_tunnel::install_tunnel_resolver(std::sync::Arc::new(|id| {
            Ok(ConnectionStore::global().tunnel_profile(id))
        }));
    }

    /// `listed` as it is saved now, with its saved tunnel filled in, for a tool
    /// that keeps it. [`Self::current`] tells by the hops whether the tunnel
    /// was edited since.
    pub fn picked(&self, listed: &ConnectionProfile) -> ConnectionProfile {
        self.with_its_tunnel(self.get(listed.id.0).unwrap_or_else(|| listed.clone()))
    }

    /// [`Self::list`] for a tool that offers the connections to pick from and
    /// keeps the picked one.
    pub fn list_to_pick(&self) -> Vec<ConnectionProfile> {
        let listed = self.list().into_iter();
        listed.map(|p| self.with_its_tunnel(p)).collect()
    }

    /// A tunnel that no longer exists stays unfilled; connecting then fails.
    pub fn with_its_tunnel(&self, mut profile: ConnectionProfile) -> ConnectionProfile {
        if let Some(tunnel) = profile
            .tunnel_profile
            .and_then(|id| self.tunnel_profile(id))
        {
            profile.transport = tunnel.chain;
            profile.ssh_tunnel = profile.transport.ssh.clone();
        }
        profile
    }

    /// Resolves a named tunnel profile into `profile.transport` before connect/test.
    pub fn resolve_tunnel_profile(profile: &mut ConnectionProfile) -> Result<(), String> {
        let Some(id) = profile.tunnel_profile else {
            return Ok(());
        };
        let Some(tunnel) = ConnectionStore::global().tunnel_profile(id) else {
            return Err(crate::localization::text(
                "connections.store.tunnel_profile_missing",
            ));
        };
        profile.transport = tunnel.chain;
        profile.ssh_tunnel = profile.transport.ssh.clone();
        Ok(())
    }

    /// Produces a secret-free export bundle of every saved connection and its
    /// client/project/environment graph. Passwords and secret references are
    /// omitted; SQL logins retain only the username.
    ///
    /// This was Export Connections' file before both exports moved to the
    /// one connection file (`credential_export`). Import Connections still
    /// reads it; tests write it to have a real old file to read.
    #[cfg(test)]
    pub fn export_bundle(&self) -> ProfileExportBundle {
        let guard = self.inner.read();
        ProfileExportBundle {
            version: PROFILE_EXPORT_VERSION,
            profiles: guard.profiles.iter().map(export_profile).collect(),
            clients: guard.clients.iter().map(export_client_entity).collect(),
            projects: guard.projects.iter().map(export_project_entity).collect(),
            environments: guard
                .environments
                .iter()
                .map(export_environment_entity)
                .collect(),
            sql_auth_accounts: guard
                .sql_auth_accounts
                .iter()
                .map(|account| ExportedSqlAuthAccount {
                    name: account.name.clone(),
                    username: account.username.clone(),
                })
                .collect(),
        }
    }

    /// Merges a secret-free export bundle into this store. Profiles always
    /// receive fresh ids; entities merge by name; existing ids are never
    /// overwritten. Returns the number of profiles imported.
    pub fn import_bundle(&self, bundle: &ProfileExportBundle) -> usize {
        let mut guard = self.inner.write();
        for exported in &bundle.clients {
            merge_client_entity(&mut guard, exported);
        }
        for exported in &bundle.projects {
            merge_project_entity(&mut guard, exported);
        }
        for exported in &bundle.environments {
            merge_environment_entity(&mut guard, exported);
        }
        for exported in &bundle.sql_auth_accounts {
            merge_sql_auth_account(&mut guard, exported);
        }
        let mut imported = 0usize;
        for exported in &bundle.profiles {
            guard.profiles.push(exported.into_profile());
            imported += 1;
        }
        drop(guard);
        if imported > 0
            || !bundle.clients.is_empty()
            || !bundle.projects.is_empty()
            || !bundle.environments.is_empty()
            || !bundle.sql_auth_accounts.is_empty()
        {
            self.persist();
        }
        imported
    }
}

fn push_keychain_secret_id(secret_ref: &SecretRef, ids: &mut Vec<Uuid>) {
    if secret_ref.provider == SecretProvider::MacOsKeychain
        && let Ok(id) = Uuid::parse_str(&secret_ref.key)
    {
        ids.push(id);
    }
}

fn collect_ssh_hop_secret_ids(hop: &sqlly_core::connection::SshHop, ids: &mut Vec<Uuid>) {
    match &hop.auth {
        sqlly_core::connection::SshAuth::Password { secret_ref } => {
            push_keychain_secret_id(secret_ref, ids);
        }
        sqlly_core::connection::SshAuth::KeyFile {
            passphrase: Some(secret_ref),
            ..
        } => {
            push_keychain_secret_id(secret_ref, ids);
        }
        _ => {}
    }
}

fn collect_ssh_tunnel_secret_ids(
    tunnel: &sqlly_core::connection::SshTunnelConfig,
    ids: &mut Vec<Uuid>,
) {
    collect_ssh_hop_secret_ids(&tunnel.target, ids);
    if let Some(jump) = &tunnel.jump {
        collect_ssh_hop_secret_ids(jump, ids);
    }
}

fn collect_transport_secret_ids(transport: &TransportChain, ids: &mut Vec<Uuid>) {
    if let Some(ssh) = &transport.ssh {
        collect_ssh_tunnel_secret_ids(ssh, ids);
    }
    if let Some(password) = transport.proxy.as_ref().and_then(|p| p.password.as_ref()) {
        push_keychain_secret_id(password, ids);
    }
}

fn collect_non_auth_profile_secret_ids(profile: &ConnectionProfile, ids: &mut Vec<Uuid>) {
    if let Some(secret_ref) = profile
        .redis_sentinel
        .as_ref()
        .and_then(|s| s.sentinel_password_ref.as_ref())
    {
        push_keychain_secret_id(secret_ref, ids);
    }
    if let Some(tunnel) = &profile.ssh_tunnel {
        collect_ssh_tunnel_secret_ids(tunnel, ids);
    }
    collect_transport_secret_ids(&profile.transport, ids);
    if let Some(config) = &profile.lance_remote {
        for secret_ref in config.credentials.secret_refs() {
            push_keychain_secret_id(secret_ref, ids);
        }
    }
}

/// Every OS-keyring (`MacOsKeychain`) secret UUID referenced anywhere on
/// `profile` (primary auth password/token, Redis Sentinel password, SSH
/// tunnel password/passphrase, proxy password, warehouse secrets, and cloud
/// Lance credentials),
/// sorted and deduplicated.
pub fn profile_keychain_secret_ids(profile: &ConnectionProfile) -> Vec<Uuid> {
    let mut ids = Vec::new();
    if let Some(secret_ref) = profile.authentication.secret_ref() {
        push_keychain_secret_id(secret_ref, &mut ids);
    }
    collect_non_auth_profile_secret_ids(profile, &mut ids);
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn profile_auth_keychain_secret_id(profile: &ConnectionProfile) -> Option<Uuid> {
    let secret_ref = profile.authentication.secret_ref()?;
    if secret_ref.provider == SecretProvider::MacOsKeychain {
        Uuid::parse_str(&secret_ref.key).ok()
    } else {
        None
    }
}

fn is_secret_id_referenced_in_store(
    data: &ConnectionStoreData,
    secret_id: Uuid,
    exclude_profile_id: Option<Uuid>,
) -> bool {
    if data.profiles.iter().any(|profile| {
        Some(profile.id.0) != exclude_profile_id
            && profile_keychain_secret_ids(profile).contains(&secret_id)
    }) {
        return true;
    }
    let mut tunnel_ids = Vec::new();
    for tunnel in &data.tunnel_profiles {
        tunnel_ids.clear();
        collect_transport_secret_ids(&tunnel.chain, &mut tunnel_ids);
        if tunnel_ids.contains(&secret_id) {
            return true;
        }
    }
    false
}

/// Whether `candidate` is already claimed by another profile, a tunnel
/// profile, a non-auth secret slot on `owner_profile_id`, or an existing
/// `SqlAuthAccount` that does not already belong to `owner_profile_id`'s
/// primary auth slot.
fn is_secret_id_taken_for_auth(
    data: &ConnectionStoreData,
    candidate: Uuid,
    owner_profile_id: Option<Uuid>,
) -> bool {
    if is_secret_id_referenced_in_store(data, candidate, owner_profile_id) {
        return true;
    }
    if let Some(owner_id) = owner_profile_id
        && let Some(owner) = data.profiles.iter().find(|p| p.id.0 == owner_id)
    {
        let mut non_auth_ids = Vec::new();
        collect_non_auth_profile_secret_ids(owner, &mut non_auth_ids);
        if non_auth_ids.contains(&candidate) {
            return true;
        }
    }
    if data
        .sql_auth_accounts
        .iter()
        .any(|account| account.id == candidate)
    {
        let owned_by_profile = owner_profile_id
            .and_then(|owner_id| data.profiles.iter().find(|p| p.id.0 == owner_id))
            .is_some_and(|owner| profile_auth_keychain_secret_id(owner) == Some(candidate));
        if !owned_by_profile {
            return true;
        }
    }
    false
}

#[cfg(not(target_arch = "wasm32"))]
/// A client / project / environment from a credential file, with its icon
/// already written to disk. `None` fields leave an existing entity's value.
#[derive(Debug, Clone)]
pub struct SecuredEntity {
    pub name: String,
    pub color_hex: Option<String>,
    pub image_path: Option<String>,
    /// Only the listed flags change.
    pub safety: sqlly_core::credential_import::CredentialSafety,
}

#[cfg(not(target_arch = "wasm32"))]
/// A credential-file import ready to persist: every secret is already a
/// keyring reference and every image is already a file.
#[derive(Debug, Clone, Default)]
pub struct SecuredCredentialImport {
    pub clients: Vec<SecuredEntity>,
    pub projects: Vec<SecuredEntity>,
    pub environments: Vec<SecuredEntity>,
    /// Upserted by id (an id may belong to an existing account).
    pub sql_auth_accounts: Vec<SqlAuthAccount>,
    /// Upserted by id (an id may belong to an existing tunnel profile).
    pub tunnel_profiles: Vec<TunnelProfile>,
    pub profiles: Vec<ConnectionProfile>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ConnectionStore {
    /// Where imported entity icons are written, next to `connections.json`.
    pub fn entity_images_dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(|dir| dir.join("entity-images"))
            .unwrap_or_else(|| PathBuf::from("entity-images"))
    }

    /// Merges a secured credential import in one write and one save. Entities
    /// merge by name; accounts and tunnel profiles upsert by id; profiles are
    /// appended. Refuses (changing nothing) when the on-disk store was corrupt
    /// at load, since the result could not be saved.
    pub fn apply_credential_import(&self, import: SecuredCredentialImport) -> Result<(), String> {
        if self.persist_blocked() {
            return Err(crate::localization::text(
                "connections.store.import_blocked_by_unreadable_store",
            ));
        }
        let mut guard = self.inner.write();
        for entity in &import.clients {
            merge_secured_entity(&mut guard.clients, entity);
        }
        for entity in &import.projects {
            merge_secured_entity(&mut guard.projects, entity);
        }
        for entity in &import.environments {
            merge_secured_entity(&mut guard.environments, entity);
        }
        for account in import.sql_auth_accounts {
            match guard
                .sql_auth_accounts
                .iter_mut()
                .find(|a| a.id == account.id)
            {
                Some(existing) => *existing = account,
                None => guard.sql_auth_accounts.push(account),
            }
        }
        for tunnel in import.tunnel_profiles {
            match guard.tunnel_profiles.iter_mut().find(|t| t.id == tunnel.id) {
                Some(existing) => *existing = tunnel,
                None => guard.tunnel_profiles.push(tunnel),
            }
        }
        guard.profiles.extend(import.profiles);
        drop(guard);
        self.persist();
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// The shape shared by client, project, and environment entities.
trait NamedEntity {
    fn entity_name(&self) -> &str;
    fn look_mut(
        &mut self,
    ) -> (
        &mut Option<String>,
        &mut Option<String>,
        &mut SafetyFeatures,
    );
    fn named(name: String) -> Self;
}

#[cfg(not(target_arch = "wasm32"))]
macro_rules! named_entity {
    ($ty:ty) => {
        impl NamedEntity for $ty {
            fn entity_name(&self) -> &str {
                &self.name
            }
            fn look_mut(
                &mut self,
            ) -> (
                &mut Option<String>,
                &mut Option<String>,
                &mut SafetyFeatures,
            ) {
                (&mut self.color_hex, &mut self.image_path, &mut self.safety)
            }
            fn named(name: String) -> Self {
                Self {
                    id: Uuid::new_v4(),
                    name,
                    color_hex: None,
                    image_path: None,
                    safety: SafetyFeatures::default(),
                }
            }
        }
    };
}
#[cfg(not(target_arch = "wasm32"))]
named_entity!(ClientEntity);
#[cfg(not(target_arch = "wasm32"))]
named_entity!(ProjectEntity);
#[cfg(not(target_arch = "wasm32"))]
named_entity!(EnvironmentEntity);

#[cfg(not(target_arch = "wasm32"))]
fn merge_secured_entity<T: NamedEntity>(items: &mut Vec<T>, entity: &SecuredEntity) {
    if !items
        .iter()
        .any(|e| same_name(e.entity_name(), &entity.name))
    {
        items.push(T::named(entity.name.trim().to_owned()));
    }
    for item in items.iter_mut() {
        if !same_name(item.entity_name(), &entity.name) {
            continue;
        }
        let (color, image, safety) = item.look_mut();
        if let Some(hex) = &entity.color_hex {
            *color = Some(hex.clone());
        }
        if let Some(path) = &entity.image_path {
            *image = Some(path.clone());
        }
        let mut merged = export_safety_features(safety);
        entity.safety.apply_to(&mut merged);
        *safety = import_safety_features(&merged);
    }
}

trait IdentifiableEntity {
    fn entity_id(&self) -> Uuid;
    fn group_name(&self) -> &str;
    fn rules(&self) -> &SafetyFeatures;
}

fn same_name(one: &str, other: &str) -> bool {
    one.trim().eq_ignore_ascii_case(other.trim())
}

fn all_named<'a, T: IdentifiableEntity>(entities: &'a [T], name: Option<&str>) -> Vec<&'a T> {
    sqlly_core::groups_named(entities, name, T::group_name)
}

fn by_name<'a, T: IdentifiableEntity>(entities: &'a [T], name: &str) -> Option<&'a T> {
    all_named(entities, Some(name)).first().copied()
}

impl GroupKind {
    fn has(self, data: &ConnectionStoreData, name: &str) -> bool {
        match self {
            Self::Client => by_name(&data.clients, name).is_some(),
            Self::Project => by_name(&data.projects, name).is_some(),
        }
    }
}

/// The clients, projects and environments `profile` has its rules from.
fn groups_of(data: &ConnectionStoreData, profile: &ConnectionProfile) -> [Vec<Uuid>; 3] {
    fn ids<T: IdentifiableEntity>(entities: Vec<&T>) -> Vec<Uuid> {
        entities.into_iter().map(T::entity_id).collect()
    }
    let environments = &data.environments;
    [
        ids(all_named(&data.clients, profile.client.as_deref())),
        ids(all_named(&data.projects, profile.project.as_deref())),
        ids(profile.environment.find_entities(environments, |e| &e.name)),
    ]
}

/// What the groups `ids` hand down together, each as in the first of `stores`
/// that has it.
fn rules_of(ids: &[Uuid], stores: [&ConnectionStoreData; 2]) -> SafetyFeatures {
    fn in_list<T: IdentifiableEntity>(entities: &[T], id: Uuid) -> Option<&SafetyFeatures> {
        let entity = entities.iter().find(|e| e.entity_id() == id)?;
        Some(entity.rules())
    }
    let find = |id: Uuid| {
        stores.iter().find_map(|data| {
            in_list(&data.clients, id)
                .or_else(|| in_list(&data.projects, id))
                .or_else(|| in_list(&data.environments, id))
        })
    };
    let mut all = SafetyFeatures::default();
    for rules in ids.iter().filter_map(|id| find(*id)) {
        all.use_outer_transaction_rollback_scope |= rules.use_outer_transaction_rollback_scope;
        all.only_allow_select |= rules.only_allow_select;
        all.use_confirmation_dialog |= rules.use_confirmation_dialog;
        all.require_ai_review_for_data_changes |= rules.require_ai_review_for_data_changes;
        all.require_approved_changes |= rules.require_approved_changes;
        all.require_touch_id_to_connect |= rules.require_touch_id_to_connect;
        all.require_touch_id_for_non_select |= rules.require_touch_id_for_non_select;
        all.is_production |= rules.is_production;
    }
    all
}

/// Old and new name of what is called something else in `now`.
fn renames<T: IdentifiableEntity>(before: &[T], now: &[T]) -> Vec<(String, String)> {
    before
        .iter()
        .filter_map(|old| {
            let new = now.iter().find(|e| e.entity_id() == old.entity_id())?;
            let (old, new) = (old.group_name(), new.group_name());
            (!same_name(old, new)).then(|| (old.trim().to_owned(), new.trim().to_owned()))
        })
        .collect()
}

/// Lets the connections in `data` follow a client or project that had another
/// name in `before`. A provisioned one comes back with the old name at the
/// next start, so it does not follow.
///
/// Not for the connections in `named_now`: their names are the ones of `data`.
/// Returns the connections that got another name.
fn carry_new_names(
    before: &ConnectionStoreData,
    data: &mut ConnectionStoreData,
    named_now: &[Uuid],
) -> Vec<Uuid> {
    fn follow<T: IdentifiableEntity>(before: &[T], now: &[T], name: &mut Option<String>) {
        // One of two with the same name goes without the connections: the
        // other one still has them.
        let &[old] = all_named(before, name.as_deref()).as_slice() else {
            return;
        };
        if let Some(new) = now.iter().find(|e| e.entity_id() == old.entity_id())
            && new.group_name() != old.group_name()
        {
            *name = Some(new.group_name().to_owned());
        }
    }
    let ConnectionStoreData {
        profiles,
        clients,
        projects,
        ..
    } = data;
    let follows = |p: &&mut ConnectionProfile| !is_provisioned(p) && !named_now.contains(&p.id.0);
    let mut followed = Vec::new();
    for profile in profiles.iter_mut().filter(follows) {
        let names = (profile.client.clone(), profile.project.clone());
        follow(&before.clients, clients, &mut profile.client);
        follow(&before.projects, projects, &mut profile.project);
        if names != (profile.client.clone(), profile.project.clone()) {
            followed.push(profile.id.0);
        }
    }
    followed
}

impl IdentifiableEntity for ClientEntity {
    fn entity_id(&self) -> Uuid {
        self.id
    }
    fn group_name(&self) -> &str {
        &self.name
    }
    fn rules(&self) -> &SafetyFeatures {
        &self.safety
    }
}
impl IdentifiableEntity for ProjectEntity {
    fn entity_id(&self) -> Uuid {
        self.id
    }
    fn group_name(&self) -> &str {
        &self.name
    }
    fn rules(&self) -> &SafetyFeatures {
        &self.safety
    }
}
impl IdentifiableEntity for EnvironmentEntity {
    fn entity_id(&self) -> Uuid {
        self.id
    }
    fn group_name(&self) -> &str {
        &self.name
    }
    fn rules(&self) -> &SafetyFeatures {
        &self.safety
    }
}

/// Replaces the entity with a matching id if present, otherwise appends it.
fn upsert_by_id<T: IdentifiableEntity>(items: &mut Vec<T>, entity: T) {
    let id = entity.entity_id();
    if let Some(existing) = items.iter_mut().find(|e| e.entity_id() == id) {
        *existing = entity;
    } else {
        items.push(entity);
    }
}

pub(crate) fn export_safety_features(safety: &SafetyFeatures) -> ExportedSafetyFeatures {
    ExportedSafetyFeatures {
        use_outer_transaction_rollback_scope: safety.use_outer_transaction_rollback_scope,
        only_allow_select: safety.only_allow_select,
        use_confirmation_dialog: safety.use_confirmation_dialog,
        require_ai_review_for_data_changes: safety.require_ai_review_for_data_changes,
        require_approved_changes: safety.require_approved_changes,
        allow_unconstrained_update: safety.allow_unconstrained_update,
        allow_unconstrained_delete: safety.allow_unconstrained_delete,
        require_touch_id_to_connect: safety.require_touch_id_to_connect,
        require_touch_id_for_non_select: safety.require_touch_id_for_non_select,
        is_production: safety.is_production,
    }
}

fn import_safety_features(safety: &ExportedSafetyFeatures) -> SafetyFeatures {
    SafetyFeatures {
        use_outer_transaction_rollback_scope: safety.use_outer_transaction_rollback_scope,
        only_allow_select: safety.only_allow_select,
        use_confirmation_dialog: safety.use_confirmation_dialog,
        require_ai_review_for_data_changes: safety.require_ai_review_for_data_changes,
        require_approved_changes: safety.require_approved_changes,
        allow_unconstrained_update: safety.allow_unconstrained_update,
        allow_unconstrained_delete: safety.allow_unconstrained_delete,
        require_touch_id_to_connect: safety.require_touch_id_to_connect,
        require_touch_id_for_non_select: safety.require_touch_id_for_non_select,
        is_production: safety.is_production,
    }
}

#[cfg(test)]
fn export_client_entity(entity: &ClientEntity) -> ExportedClientEntity {
    ExportedClientEntity {
        name: entity.name.clone(),
        color_hex: entity.color_hex.clone(),
        image_path: entity.image_path.clone(),
        safety: export_safety_features(&entity.safety),
    }
}

#[cfg(test)]
fn export_project_entity(entity: &ProjectEntity) -> ExportedProjectEntity {
    ExportedProjectEntity {
        name: entity.name.clone(),
        color_hex: entity.color_hex.clone(),
        image_path: entity.image_path.clone(),
        safety: export_safety_features(&entity.safety),
    }
}

#[cfg(test)]
fn export_environment_entity(entity: &EnvironmentEntity) -> ExportedEnvironmentEntity {
    ExportedEnvironmentEntity {
        name: entity.name.clone(),
        color_hex: entity.color_hex.clone(),
        image_path: entity.image_path.clone(),
        safety: export_safety_features(&entity.safety),
    }
}

fn merge_client_entity(data: &mut ConnectionStoreData, exported: &ExportedClientEntity) {
    let mut known = false;
    let named = |entity: &&mut ClientEntity| same_name(&entity.name, &exported.name);
    for existing in data.clients.iter_mut().filter(named) {
        existing.color_hex = exported.color_hex.clone();
        existing.image_path = exported.image_path.clone();
        existing.safety = import_safety_features(&exported.safety);
        known = true;
    }
    if known {
        return;
    }
    data.clients.push(ClientEntity {
        id: Uuid::new_v4(),
        name: exported.name.trim().to_owned(),
        color_hex: exported.color_hex.clone(),
        image_path: exported.image_path.clone(),
        safety: import_safety_features(&exported.safety),
    });
}

fn merge_project_entity(data: &mut ConnectionStoreData, exported: &ExportedProjectEntity) {
    let mut known = false;
    let named = |entity: &&mut ProjectEntity| same_name(&entity.name, &exported.name);
    for existing in data.projects.iter_mut().filter(named) {
        existing.color_hex = exported.color_hex.clone();
        existing.image_path = exported.image_path.clone();
        existing.safety = import_safety_features(&exported.safety);
        known = true;
    }
    if known {
        return;
    }
    data.projects.push(ProjectEntity {
        id: Uuid::new_v4(),
        name: exported.name.trim().to_owned(),
        color_hex: exported.color_hex.clone(),
        image_path: exported.image_path.clone(),
        safety: import_safety_features(&exported.safety),
    });
}

fn merge_environment_entity(data: &mut ConnectionStoreData, exported: &ExportedEnvironmentEntity) {
    let mut known = false;
    let named = |entity: &&mut EnvironmentEntity| same_name(&entity.name, &exported.name);
    for existing in data.environments.iter_mut().filter(named) {
        existing.color_hex = exported.color_hex.clone();
        existing.image_path = exported.image_path.clone();
        existing.safety = import_safety_features(&exported.safety);
        known = true;
    }
    if known {
        return;
    }
    data.environments.push(EnvironmentEntity {
        id: Uuid::new_v4(),
        name: exported.name.trim().to_owned(),
        color_hex: exported.color_hex.clone(),
        image_path: exported.image_path.clone(),
        safety: import_safety_features(&exported.safety),
    });
}

fn merge_sql_auth_account(data: &mut ConnectionStoreData, exported: &ExportedSqlAuthAccount) {
    if data.sql_auth_accounts.iter().any(|account| {
        account.username.eq_ignore_ascii_case(&exported.username)
            && account.name.eq_ignore_ascii_case(&exported.name)
    }) {
        return;
    }
    data.sql_auth_accounts.push(SqlAuthAccount {
        id: Uuid::new_v4(),
        name: exported.name.clone(),
        username: exported.username.clone(),
    });
}

/// Returns true when serialized export JSON contains no secret material.
pub fn export_bundle_json_is_secret_free(json: &str) -> bool {
    let lower = json.to_ascii_lowercase();
    !lower.contains("secret_ref")
        && !lower.contains("macoskeychain")
        && !lower.contains("\"password\"")
        && !lower.contains("runtime_entra_access_token")
        && !lower.contains("runtime_cloud_iam_token")
}

impl Default for ConnectionStore {
    fn default() -> Self {
        Self::load_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_sql_login_sets_in_memory_secret() {
        let profile = ConnectionStore::create_sql_login(
            "test",
            "localhost",
            1433,
            None,
            "sa",
            "password123",
            true,
            false,
        );
        match &profile.authentication {
            AuthenticationType::SqlLogin {
                username,
                secret_ref,
                ..
            } => {
                assert_eq!(username, "sa");
                assert_eq!(secret_ref.provider, SecretProvider::InMemory);
                assert_eq!(secret_ref.key, "password123");
            }
            _ => panic!("expected SqlLogin"),
        }
        assert_eq!(profile.server, "localhost");
        assert_eq!(profile.port, 1433);
    }

    /// Gridex #18: a connection opened from a connection URL is listed for
    /// the session but its profile, and the password it holds in memory,
    /// never reach the saved file, even when other saves happen.
    #[test]
    fn unsaved_connections_never_reach_the_file() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-unsaved-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let saved = ConnectionStore::create_sql_login(
            "saved",
            "localhost",
            3306,
            None,
            "app",
            "",
            false,
            false,
        );
        store.add(saved.clone());
        let parsed =
            sqlly_core::parse_connection_url("mysql://app:url-secret@db.example:3307/sales")
                .unwrap();
        let unsaved = sqlly_core::connect_url::unsaved_profile(&parsed).unwrap();
        let unsaved_id = unsaved.id.0;
        store.add_unsaved(unsaved);
        assert!(store.is_unsaved(unsaved_id));
        assert!(store.get(unsaved_id).is_some());
        assert_eq!(store.list().len(), 2);
        // Any later save rewrites the file.
        let _ = store.record_connected(unsaved_id, Utc::now());
        store.update(saved.id.0, saved.clone());

        let text = std::fs::read_to_string(&tmp).unwrap();
        assert!(!text.contains("url-secret"), "{text}");
        assert!(!text.contains("db.example"), "{text}");
        let reopened = ConnectionStore::from_path(&tmp);
        assert!(reopened.get(unsaved_id).is_none());
        assert!(reopened.get(saved.id.0).is_some());
        let _ = std::fs::remove_file(&tmp);
    }

    /// iCloud sync reads this snapshot: a session-only connection opened
    /// from a URL must not be in it.
    #[test]
    fn sync_snapshot_leaves_out_unsaved_connections() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-sync-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let parsed =
            sqlly_core::parse_connection_url("mysql://app:url-secret@db.example:3307/sales")
                .unwrap();
        let unsaved = sqlly_core::connect_url::unsaved_profile(&parsed).unwrap();
        let id = unsaved.id.0;
        store.add_unsaved(unsaved);
        let snapshot = store.sync_snapshot().expect("store is writable");
        assert!(snapshot.profiles.iter().all(|p| p.id.0 != id));
        let _ = std::fs::remove_file(&tmp);
    }

    /// Saving a session-only connection from the editor keeps it, so the
    /// password the editor wrote to the keyring belongs to a saved profile.
    #[test]
    fn saving_an_unsaved_connection_keeps_it() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-keep-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let parsed =
            sqlly_core::parse_connection_url("mysql://app:url-secret@db.example:3307/sales")
                .unwrap();
        let unsaved = sqlly_core::connect_url::unsaved_profile(&parsed).unwrap();
        let id = unsaved.id.0;
        store.add_unsaved(unsaved.clone());
        // Still carrying the URL's password inline: it must stay unsaved.
        store.keep_unsaved(id);
        assert!(store.is_unsaved(id));
        // The editor's save swaps in a keyring-backed secret, then keeps it.
        let mut edited = unsaved;
        edited.authentication = sqlly_core::AuthenticationType::SqlLogin {
            username: "app".into(),
            secret_ref: sqlly_core::SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: Uuid::new_v4().to_string(),
            },
        };
        store.update(id, edited);
        store.keep_unsaved(id);
        assert!(!store.is_unsaved(id));
        let reopened = ConnectionStore::from_path(&tmp);
        assert!(reopened.get(id).is_some());
        let text = std::fs::read_to_string(&tmp).unwrap();
        assert!(!text.contains("url-secret"), "{text}");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn health_updates_persist_without_rewriting_profile_fields() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-health-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let profile = ConnectionStore::create_sql_login(
            "health",
            "localhost",
            1433,
            None,
            "sa",
            "memory-only-secret",
            true,
            false,
        );
        let id = profile.id.0;
        store.add(profile);
        let tested_at = Utc::now();

        assert!(store.record_failure(id, tested_at, "password=hunter2 refused"));
        let failed = store.get(id).unwrap();
        assert_eq!(
            failed.status.last_error_summary.as_deref(),
            Some("password=<redacted> refused")
        );
        assert!(store.record_test_success(id, tested_at));

        let reopened = ConnectionStore::from_path(&tmp);
        let healthy = reopened.get(id).unwrap();
        assert_eq!(healthy.name, "health");
        assert_eq!(
            healthy.status.last_test_status,
            Some(sqlly_core::ConnectionTestStatus::Succeeded)
        );
        assert!(healthy.status.last_error_summary.is_none());
        assert!(!reopened.record_connected(Uuid::new_v4(), tested_at));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn store_add_update_remove_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-store-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        assert!(store.list().is_empty());

        let profile = ConnectionStore::create_sql_login(
            "test",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        );
        let id = profile.id.0;
        store.add(profile);
        assert_eq!(store.list().len(), 1);

        let mut updated = store.get(id).unwrap();
        updated.server = "changed".to_string();
        store.update(id, updated);
        assert_eq!(store.get(id).unwrap().server, "changed");

        store.remove(id);
        assert!(store.list().is_empty());

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn add_after_inserts_beside_the_anchor_and_appends_when_the_anchor_is_gone() {
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-add-after-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let make = |name: &str| {
            ConnectionStore::create_sql_login(name, "localhost", 1433, None, "sa", "", true, false)
        };
        let first = make("first");
        let last = make("last");
        let first_id = first.id.0;
        store.add(first);
        store.add(last);

        let copy = make("first (copy)");
        let copy_id = copy.id.0;
        store.add_after(first_id, copy);
        let names: Vec<String> = store.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["first", "first (copy)", "last"]);

        // The order survives a reload — it is what the persisted file holds.
        let reopened = ConnectionStore::from_path(&tmp);
        let names: Vec<String> = reopened.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["first", "first (copy)", "last"]);
        assert!(reopened.get(copy_id).is_some());

        // A vanished anchor degrades to a plain append rather than a lost save.
        store.add_after(Uuid::new_v4(), make("orphan"));
        let names: Vec<String> = store.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["first", "first (copy)", "last", "orphan"]);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn migrate_in_memory_sql_password_to_keychain() {
        keyring::mock::install();
        let tmp = std::env::temp_dir().join(format!("sqlly-test-migrate-pwd-{}", Uuid::new_v4()));
        let legacy_password = "legacy-cleartext-password";
        let profile_id = Uuid::new_v4();
        let data = ConnectionStoreData {
            groups_checked: true,
            version: STORE_VERSION,
            profiles: vec![ConnectionProfile {
                id: ConnectionId(profile_id),
                name: "Legacy".to_string(),
                server: "localhost".to_string(),
                port: 1433,
                database: None,
                database_type: Default::default(),
                environment: Default::default(),
                client: None,
                project: None,
                authentication: AuthenticationType::SqlLogin {
                    username: "sa".to_string(),
                    secret_ref: SecretRef {
                        provider: SecretProvider::InMemory,
                        key: legacy_password.to_string(),
                    },
                },
                encrypt: true,
                trust_server_certificate: false,
                tls_mode: sqlly_core::TlsMode::Legacy,
                tls_ca_file: None,
                tls_client_cert_file: None,
                tls_client_key_file: None,
                timeout_seconds: 30,
                statement_timeout_seconds: None,
                application_name: "SQLLY".to_string(),
                auto_wrap_rollback: false,
                block_all_but_select: false,
                require_approved_changes: false,
                ai_may_read_files: false,
                confirm_data_changes: false,
                allow_unbounded_mutations: false,
                confirm_redis_flush_commands: true,
                redis_continue_on_error: false,
                production_override: None,
                rollback_policy_defaulted: false,
                entra_account: None,
                runtime_entra_access_token: None,
                runtime_cloud_iam_token: None,
                runtime_database_user: None,
                enforce_read_only: false,
                provenance: Default::default(),
                status: Default::default(),
                route: Default::default(),
                ssh_tunnel: None,
                tunnel_profile: None,
                transport: TransportChain::default(),
                favorite: false,
                startup_sql: None,
                notes: None,
                redis_key_delimiter: None,
                redis_sentinel: None,
                redis_cluster: None,
                engine_auto_detect: false,
                redis_db_aliases: Default::default(),
                redis_visible_databases: None,
                redis_entra_user: None,
                clickhouse_native_port: None,
                hidden_schemas: Default::default(),
                display_time_zone: None,
                lance_remote: None,
                warehouse: None,
                semantic_model: None,
                oracle_options: None,
                masking: sqlly_core::MaskingOverrides::default(),
                tls_trust_os_roots: false,
                tls_direct: false,
            }],
            clients: Vec::new(),
            projects: Vec::new(),
            environments: built_in_environments(),
            sql_auth_accounts: Vec::new(),
            server_grouping: ServerGroupingMode::default(),
            tunnel_profiles: Vec::new(),
        };
        let json = serde_json::to_string_pretty(&data).unwrap();
        std::fs::write(&tmp, json).unwrap();

        let store = ConnectionStore::from_path(&tmp);
        let profile = store.get(profile_id).unwrap();
        let AuthenticationType::SqlLogin { secret_ref, .. } = &profile.authentication else {
            panic!("expected SQL login");
        };
        assert_eq!(secret_ref.provider, SecretProvider::MacOsKeychain);
        let account_id = Uuid::parse_str(&secret_ref.key).expect("uuid key");
        assert_eq!(
            crate::sql_credentials::load_password(account_id)
                .unwrap()
                .as_deref(),
            Some(legacy_password)
        );
        let accounts = store.sql_auth_accounts();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].id, account_id);
        assert_eq!(accounts[0].username, "sa");

        let disk = std::fs::read_to_string(&tmp).unwrap();
        assert!(!disk.contains(legacy_password));

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn older_store_versions_are_rewritten_at_the_current_version() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-version-{}", Uuid::new_v4()));
        std::fs::write(&tmp, r#"{"version":1,"profiles":[]}"#).unwrap();
        let store = ConnectionStore::from_path(&tmp);
        assert_eq!(store.inner.read().version, STORE_VERSION);
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&tmp).unwrap()).unwrap();
        assert_eq!(disk["version"], STORE_VERSION);
        let _ = std::fs::remove_file(&tmp);
    }

    // https://github.com/OtterMind/Chat2DB/issues/1752
    #[test]
    fn upgrading_an_older_store_keeps_groups_and_their_members() {
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-upgrade-groups-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let client_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        store.upsert_client(ClientEntity {
            id: client_id,
            name: "Acme".into(),
            color_hex: None,
            image_path: None,
            safety: SafetyFeatures::default(),
        });
        store.upsert_project(ProjectEntity {
            id: project_id,
            name: "Billing".into(),
            color_hex: None,
            image_path: None,
            safety: SafetyFeatures::default(),
        });
        let mut profile = ConnectionStore::create_sql_login(
            "grouped",
            "localhost",
            1433,
            None,
            "sa",
            "",
            true,
            false,
        );
        profile.client = Some("Acme".into());
        profile.project = Some("Billing".into());
        store.add(profile);
        store.set_server_grouping(ServerGroupingMode::ByClient);
        drop(store);

        // Pretend an older build wrote the file.
        let mut disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&tmp).unwrap()).unwrap();
        disk["version"] = serde_json::json!(1u32);
        std::fs::write(&tmp, serde_json::to_vec_pretty(&disk).unwrap()).unwrap();

        for reopened in [
            ConnectionStore::from_path(&tmp),
            ConnectionStore::from_path(&tmp),
        ] {
            assert_eq!(reopened.inner.read().version, STORE_VERSION);
            assert_eq!(reopened.server_grouping(), ServerGroupingMode::ByClient);
            assert!(
                reopened
                    .clients()
                    .iter()
                    .any(|c| c.id == client_id && c.name == "Acme")
            );
            assert!(
                reopened
                    .projects()
                    .iter()
                    .any(|p| p.id == project_id && p.name == "Billing")
            );
            let profiles = reopened.list();
            assert_eq!(profiles.len(), 1);
            assert_eq!(profiles[0].client.as_deref(), Some("Acme"));
            assert_eq!(profiles[0].project.as_deref(), Some("Billing"));
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn migrate_skips_empty_in_memory_sql_password() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-migrate-empty-{}", Uuid::new_v4()));
        let profile_id = Uuid::new_v4();
        let data = ConnectionStoreData {
            groups_checked: true,
            version: STORE_VERSION,
            profiles: vec![ConnectionProfile {
                id: ConnectionId(profile_id),
                name: "Sample".to_string(),
                server: "preview".to_string(),
                port: 0,
                database: None,
                database_type: Default::default(),
                environment: Default::default(),
                client: None,
                project: None,
                authentication: AuthenticationType::SqlLogin {
                    username: "preview".to_string(),
                    secret_ref: SecretRef {
                        provider: SecretProvider::InMemory,
                        key: String::new(),
                    },
                },
                encrypt: false,
                trust_server_certificate: false,
                tls_mode: sqlly_core::TlsMode::Legacy,
                tls_ca_file: None,
                tls_client_cert_file: None,
                tls_client_key_file: None,
                timeout_seconds: 30,
                statement_timeout_seconds: None,
                application_name: "SQLLY".to_string(),
                auto_wrap_rollback: false,
                block_all_but_select: false,
                require_approved_changes: false,
                ai_may_read_files: false,
                confirm_data_changes: false,
                allow_unbounded_mutations: false,
                confirm_redis_flush_commands: true,
                redis_continue_on_error: false,
                production_override: None,
                rollback_policy_defaulted: false,
                entra_account: None,
                runtime_entra_access_token: None,
                runtime_cloud_iam_token: None,
                runtime_database_user: None,
                enforce_read_only: false,
                provenance: Default::default(),
                status: Default::default(),
                route: Default::default(),
                ssh_tunnel: None,
                tunnel_profile: None,
                transport: TransportChain::default(),
                favorite: false,
                startup_sql: None,
                notes: None,
                redis_key_delimiter: None,
                redis_sentinel: None,
                redis_cluster: None,
                engine_auto_detect: false,
                redis_db_aliases: Default::default(),
                redis_visible_databases: None,
                redis_entra_user: None,
                clickhouse_native_port: None,
                hidden_schemas: Default::default(),
                display_time_zone: None,
                lance_remote: None,
                warehouse: None,
                semantic_model: None,
                oracle_options: None,
                masking: sqlly_core::MaskingOverrides::default(),
                tls_trust_os_roots: false,
                tls_direct: false,
            }],
            clients: Vec::new(),
            projects: Vec::new(),
            environments: built_in_environments(),
            sql_auth_accounts: Vec::new(),
            server_grouping: ServerGroupingMode::default(),
            tunnel_profiles: Vec::new(),
        };
        std::fs::write(&tmp, serde_json::to_string_pretty(&data).unwrap()).unwrap();

        let store = ConnectionStore::from_path(&tmp);
        let profile = store.get(profile_id).unwrap();
        let AuthenticationType::SqlLogin { secret_ref, .. } = &profile.authentication else {
            panic!("expected SQL login");
        };
        assert_eq!(secret_ref.provider, SecretProvider::InMemory);
        assert!(secret_ref.key.is_empty());
        assert!(store.sql_auth_accounts().is_empty());

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn migrate_skips_profiles_already_on_keychain() {
        keyring::mock::install();
        let tmp = std::env::temp_dir().join(format!("sqlly-test-migrate-skip-{}", Uuid::new_v4()));
        let account_id = Uuid::new_v4();
        crate::sql_credentials::store_password(account_id, "stored-secret").unwrap();
        let profile_id = Uuid::new_v4();
        let data = ConnectionStoreData {
            groups_checked: true,
            version: STORE_VERSION,
            profiles: vec![ConnectionProfile {
                id: ConnectionId(profile_id),
                name: "Saved".to_string(),
                server: "localhost".to_string(),
                port: 1433,
                database: None,
                database_type: Default::default(),
                environment: Default::default(),
                client: None,
                project: None,
                authentication: AuthenticationType::SqlLogin {
                    username: "sa".to_string(),
                    secret_ref: SecretRef {
                        provider: SecretProvider::MacOsKeychain,
                        key: account_id.to_string(),
                    },
                },
                encrypt: true,
                trust_server_certificate: false,
                tls_mode: sqlly_core::TlsMode::Legacy,
                tls_ca_file: None,
                tls_client_cert_file: None,
                tls_client_key_file: None,
                timeout_seconds: 30,
                statement_timeout_seconds: None,
                application_name: "SQLLY".to_string(),
                auto_wrap_rollback: false,
                block_all_but_select: false,
                require_approved_changes: false,
                ai_may_read_files: false,
                confirm_data_changes: false,
                allow_unbounded_mutations: false,
                confirm_redis_flush_commands: true,
                redis_continue_on_error: false,
                production_override: None,
                rollback_policy_defaulted: false,
                entra_account: None,
                runtime_entra_access_token: None,
                runtime_cloud_iam_token: None,
                runtime_database_user: None,
                enforce_read_only: false,
                provenance: Default::default(),
                status: Default::default(),
                route: Default::default(),
                ssh_tunnel: None,
                tunnel_profile: None,
                transport: TransportChain::default(),
                favorite: false,
                startup_sql: None,
                notes: None,
                redis_key_delimiter: None,
                redis_sentinel: None,
                redis_cluster: None,
                engine_auto_detect: false,
                redis_db_aliases: Default::default(),
                redis_visible_databases: None,
                redis_entra_user: None,
                clickhouse_native_port: None,
                hidden_schemas: Default::default(),
                display_time_zone: None,
                lance_remote: None,
                warehouse: None,
                semantic_model: None,
                oracle_options: None,
                masking: sqlly_core::MaskingOverrides::default(),
                tls_trust_os_roots: false,
                tls_direct: false,
            }],
            clients: Vec::new(),
            projects: Vec::new(),
            environments: built_in_environments(),
            sql_auth_accounts: vec![SqlAuthAccount {
                id: account_id,
                name: "Saved".to_string(),
                username: "sa".to_string(),
            }],
            server_grouping: ServerGroupingMode::default(),
            tunnel_profiles: Vec::new(),
        };
        std::fs::write(&tmp, serde_json::to_string_pretty(&data).unwrap()).unwrap();

        let store = ConnectionStore::from_path(&tmp);
        assert_eq!(store.sql_auth_accounts().len(), 1);
        assert_eq!(store.sql_auth_accounts()[0].id, account_id);

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn sql_auth_account_metadata_round_trips_without_password() {
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-sql-accounts-{}.json", Uuid::new_v4()));
        let id = Uuid::new_v4();
        let store = ConnectionStore::from_path(&tmp);
        store.upsert_sql_auth_account(SqlAuthAccount {
            id,
            name: "Reporting".to_string(),
            username: "report_user".to_string(),
        });

        let reloaded = ConnectionStore::from_path(&tmp);
        assert_eq!(
            reloaded.sql_auth_accounts(),
            vec![SqlAuthAccount {
                id,
                name: "Reporting".to_string(),
                username: "report_user".to_string(),
            }]
        );
        let json = std::fs::read_to_string(&tmp).unwrap();
        assert!(!json.contains("password"));

        reloaded.remove_sql_auth_account(id);
        assert!(reloaded.sql_auth_accounts().is_empty());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn built_in_environments_have_fixed_ids() {
        let envs = built_in_environments();
        assert_eq!(envs.len(), 4);
        assert_eq!(envs[0].name, "Dev");
        assert_eq!(envs[1].name, "Test");
        assert_eq!(envs[2].name, "Staging");
        assert_eq!(envs[3].name, "Production");
        assert_eq!(
            envs[0].id,
            Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap()
        );
        assert_eq!(
            envs[3].id,
            Uuid::parse_str("00000000-0000-0000-0000-000000000004").unwrap()
        );
    }

    #[test]
    fn fresh_store_seeds_built_in_environments() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-envs-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        assert_eq!(store.environments().len(), 4);
        assert_eq!(store.environments()[0].name, "Dev");
        assert!(store.clients().is_empty());
        assert!(store.projects().is_empty());
        assert_eq!(store.server_grouping(), ServerGroupingMode::None);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn client_upsert_replace_and_remove() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-cl-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let id = Uuid::new_v4();
        store.upsert_client(ClientEntity {
            id,
            name: "Acme".to_string(),
            color_hex: None,
            image_path: None,
            safety: SafetyFeatures::default(),
        });
        assert_eq!(store.clients().len(), 1);
        assert_eq!(store.clients()[0].name, "Acme");

        // Replace by id.
        store.upsert_client(ClientEntity {
            id,
            name: "Acme Co".to_string(),
            color_hex: Some("#1e88e5".to_string()),
            image_path: Some("/icons/acme.png".to_string()),
            safety: SafetyFeatures {
                only_allow_select: true,
                ..Default::default()
            },
        });
        assert_eq!(store.clients().len(), 1);
        assert_eq!(store.clients()[0].name, "Acme Co");
        assert_eq!(store.clients()[0].color_hex.as_deref(), Some("#1e88e5"));
        assert_eq!(
            store.clients()[0].image_path.as_deref(),
            Some("/icons/acme.png")
        );
        assert!(store.clients()[0].safety.only_allow_select);

        // A second, distinct id appends rather than replacing.
        let id2 = Uuid::new_v4();
        store.upsert_client(ClientEntity {
            id: id2,
            name: "Beta".to_string(),
            color_hex: None,
            image_path: None,
            safety: SafetyFeatures::default(),
        });
        assert_eq!(store.clients().len(), 2);

        store.remove_client(id);
        assert_eq!(store.clients().len(), 1);
        assert_eq!(store.clients()[0].name, "Beta");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn project_and_environment_crud_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-pe-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let pid = Uuid::new_v4();
        store.upsert_project(ProjectEntity {
            id: pid,
            name: "Apollo".to_string(),
            color_hex: None,
            image_path: Some("/icons/apollo.svg".to_string()),
            safety: SafetyFeatures::default(),
        });
        assert_eq!(store.projects().len(), 1);
        assert_eq!(
            store.projects()[0].image_path.as_deref(),
            Some("/icons/apollo.svg")
        );

        // Built-in environments are still present after project edits.
        assert_eq!(store.environments().len(), 4);
        let eid = store.environments()[0].id;
        store.upsert_environment(EnvironmentEntity {
            id: eid,
            name: "Dev (renamed)".to_string(),
            color_hex: Some("#ff0000".to_string()),
            image_path: Some("/icons/dev.webp".to_string()),
            safety: SafetyFeatures::default(),
        });
        // Upserting a built-in id replaces it in place (no duplicate).
        assert_eq!(store.environments().len(), 4);
        assert_eq!(store.environments()[0].name, "Dev (renamed)");
        assert_eq!(
            store.environments()[0].image_path.as_deref(),
            Some("/icons/dev.webp")
        );

        store.remove_project(pid);
        assert!(store.projects().is_empty());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn server_grouping_persists_across_reopen() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-grp-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        assert_eq!(store.server_grouping(), ServerGroupingMode::None);
        store.set_server_grouping(ServerGroupingMode::ByClient);
        assert_eq!(store.server_grouping(), ServerGroupingMode::ByClient);

        // Reopen from the same path -> persisted value survives.
        let reopened = ConnectionStore::from_path(&tmp);
        assert_eq!(reopened.server_grouping(), ServerGroupingMode::ByClient);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn legacy_store_json_without_entity_fields_loads() {
        // A pre-entity-management connections.json carries only version+profiles.
        let tmp = std::env::temp_dir().join(format!("sqlly-test-leg-{}.json", Uuid::new_v4()));
        let legacy = serde_json::json!({
            "version": 1u32,
            "profiles": [],
        });
        std::fs::write(&tmp, serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();

        let store = ConnectionStore::from_path(&tmp);
        // Missing fields default: built-in environments seeded, grouping None.
        assert_eq!(store.environments().len(), 4);
        assert_eq!(store.server_grouping(), ServerGroupingMode::None);
        assert!(store.clients().is_empty());
        assert!(store.projects().is_empty());
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn missing_store_allows_persist() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-missing-store-{}", Uuid::new_v4()));
        assert!(!tmp.exists());

        let store = ConnectionStore::from_path(&tmp);
        let profile = ConnectionStore::create_sql_login(
            "first",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        );
        store.add(profile);

        assert!(tmp.exists());
        let reopened = ConnectionStore::from_path(&tmp);
        assert_eq!(reopened.list().len(), 1);
        assert_eq!(reopened.list()[0].name, "first");
        let _ = std::fs::remove_file(&tmp);
    }

    // Regression: https://github.com/jorgerojas26/lazysql/issues/169
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn saved_connections_live_in_the_user_config_dir_not_beside_the_binary() {
        let path = ConnectionStore::default_path();
        assert!(path.ends_with(Path::new("SQLLY").join("connections.json")));
        if let Some(config) = dirs::config_dir() {
            assert!(path.starts_with(&config), "{}", path.display());
        }
        if let Some(exe_dir) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
        {
            assert!(!path.starts_with(&exe_dir), "{}", path.display());
        }
    }

    #[test]
    fn corrupt_store_refuses_persist_without_clobbering() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-corrupt-store-{}", Uuid::new_v4()));
        let corrupt = "{ not json";
        std::fs::write(&tmp, corrupt).unwrap();

        let store = ConnectionStore::from_path(&tmp);
        assert!(
            store.load_error().is_some(),
            "an unreadable store must keep its reason so startup can report it"
        );
        store.add(ConnectionStore::create_sql_login(
            "blocked",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        ));
        store.upsert_client(ClientEntity {
            id: Uuid::new_v4(),
            name: "Acme".to_string(),
            color_hex: None,
            image_path: None,
            safety: SafetyFeatures::default(),
        });

        assert_eq!(
            std::fs::read_to_string(&tmp).unwrap(),
            corrupt,
            "corrupt store must not be overwritten"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    // https://github.com/jakob/Postico/issues/900
    #[cfg(unix)]
    #[test]
    fn saved_connections_survive_a_launch_that_cannot_read_them() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("sqlly-test-unreadable-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.json");
        let saved = ConnectionStore::from_path(&path);
        for name in ["prod", "staging"] {
            saved.add(ConnectionStore::create_sql_login(
                name,
                "localhost",
                5432,
                None,
                "app",
                "pwd",
                true,
                false,
            ));
        }
        let before = std::fs::read(&path).unwrap();

        // An OS upgrade leaves the file in place but unreadable to the app.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let after_upgrade = ConnectionStore::from_path(&path);
        let blocked = after_upgrade.load_error().is_some();
        // The user adds a server to the empty-looking list.
        after_upgrade.add(ConnectionStore::create_sql_login(
            "re-added",
            "localhost",
            5432,
            None,
            "app",
            "pwd",
            true,
            false,
        ));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        assert!(
            blocked,
            "an unreadable store must be reported, not read as empty"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "the saved connections must not be replaced"
        );
        let names: Vec<String> = ConnectionStore::from_path(&path)
            .list()
            .into_iter()
            .map(|p| p.name)
            .collect();
        assert_eq!(names, ["prod", "staging"]);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.retain(|file| *file != sqlly_core::groups_checked_file(&path));
        assert_eq!(files, [path], "one store file, no second library beside it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bracketed_profile_names_round_trip() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-bracket-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let profile = ConnectionStore::create_sql_login(
            "Server [prod]]",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        );
        let id = profile.id.0;
        store.add(profile);

        let reopened = ConnectionStore::from_path(&tmp);
        assert_eq!(reopened.get(id).unwrap().name, "Server [prod]]");
        let _ = std::fs::remove_file(&tmp);
    }

    // https://github.com/RedisInsight/RedisInsight/issues/5315 — the key
    // delimiter reset to `:` on every launch. It must survive a reopen.
    #[test]
    fn redis_key_delimiter_survives_reopening_the_store() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-delim-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let mut profile = ConnectionStore::create_sql_login(
            "cache",
            "localhost",
            6379,
            None,
            "default",
            "pwd",
            true,
            false,
        );
        profile.database_type = sqlly_core::DatabaseType::Redis;
        profile.redis_key_delimiter = Some("-".into());
        let id = profile.id.0;
        store.add(profile);

        let reopened = ConnectionStore::from_path(&tmp);
        let profile = reopened.get(id).unwrap();
        assert_eq!(profile.redis_key_delimiter.as_deref(), Some("-"));
        assert_eq!(sqlly_core::redis_keys::effective_delimiter(&profile), "-");
        let _ = std::fs::remove_file(&tmp);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_masking_mark_changes_with_a_connections_masks_only() {
        let dir = tempfile::tempdir().expect("folder");
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        };
        let mut profile = ConnectionProfile::sql_login("a", "host", "user", secret);
        let none = store.masking_mark();
        store.inner.write().profiles.push(profile.clone());
        assert_eq!(store.masking_mark(), none);
        profile.masking.include.push(sqlly_core::MaskRule {
            pattern: "region".into(),
            scope: Default::default(),
        });
        store.inner.write().profiles[0] = profile;
        assert_ne!(store.masking_mark(), none);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn persist_leaves_no_tmp_files() {
        let dir = std::env::temp_dir().join(format!("sqlly-test-atomic-dir-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("connections.json");
        let store = ConnectionStore::from_path(&tmp);
        store.add(ConnectionStore::create_sql_login(
            "atomic",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        ));

        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files must be renamed away");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provisioned_connections_are_listed_but_never_saved() {
        let dir = std::env::temp_dir().join(format!("sqlly-test-provisioned-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("connections.json");
        let store = ConnectionStore::from_path(&path);
        let vars: std::collections::BTreeMap<String, String> = [
            ("SENTINEL_PW", "sentinel-secret-value"),
            (
                "SQLLY_CONNECTION_FLEET_CACHE",
                "redis+sentinel://:literal-secret-value@s1:26379,s2/mymaster?sentinelPassword=${SENTINEL_PW}",
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let provisioning = sqlly_core::provisioning::provision(None, &vars);
        assert!(
            provisioning.warnings.is_empty(),
            "{:?}",
            provisioning.warnings
        );
        store.add_provisioned(provisioning.profiles());
        // Adding twice (a second load) does not duplicate.
        store.add_provisioned(provisioning.profiles());
        let saved = ConnectionProfile::sql_login(
            "saved",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::Environment,
                key: "SA_PASSWORD".into(),
            },
        );
        store.add(saved);
        assert_eq!(store.list().len(), 2);
        let provisioned_id = provisioning.connections[0].profile.id.0;
        assert!(connection_is_provisioned_in(&store, provisioned_id));

        // An in-session edit keeps it provisioned and unsaved.
        let mut edited = store.get(provisioned_id).unwrap();
        edited.provenance = sqlly_core::ConnectionProvenance::Manual;
        edited.favorite = true;
        store.update(provisioned_id, edited);
        assert!(connection_is_provisioned_in(&store, provisioned_id));
        assert!(store.get(provisioned_id).unwrap().favorite);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"saved\""), "{text}");
        for absent in [
            "FLEET_CACHE",
            "mymaster",
            "literal-secret-value",
            "sentinel-secret-value",
        ] {
            assert!(!text.contains(absent), "{absent} leaked into {text}");
        }
        let reloaded = ConnectionStore::from_path(&path);
        assert_eq!(reloaded.list().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skipped_provisioned_connections_are_kept_as_warnings_for_startup() {
        let dir = std::env::temp_dir().join(format!("sqlly-test-provisioned-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = ConnectionStore::from_path(dir.join("connections.json"));
        assert!(store.provisioning_warnings().is_empty());
        let file = dir.join("provisioned-connections.json");
        let text = r#"{ "connections": [
            { "name": "Postgres", "url": "postgres://postgres@localhost:5432/postgres" },
            { "name": "Typo", "engine": "postgres", "server": "h",
              "authentication": { "type": "sql-login", "username": "u", "pasword": "x" } }
        ] }"#;
        let provisioning =
            sqlly_core::provisioning::provision(Some((&file, text)), &Default::default());
        store.apply_provisioning(&provisioning);

        let names: Vec<String> = store.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, vec!["Postgres".to_string()]);
        let warnings = store.provisioning_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(store.provisioning_not_loaded().as_ref(), warnings.first());
        assert!(
            warnings[0].contains("\"Typo\": skipped") && warnings[0].contains("pasword"),
            "{warnings:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A provisioned model whose password can be read on the way is named at
    /// startup.
    #[test]
    fn a_provisioned_model_with_a_readable_password_is_a_startup_warning() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let vars = [
            (
                "SQLLY_CONNECTION_PLAIN",
                "Data Source=http://bi.example/olap/msmdpump.dll;User ID=u;Password=hunter2",
            ),
            (
                "SQLLY_CONNECTION_SAFE",
                "Data Source=https://bi.example/olap/msmdpump.dll;User ID=u;Password=hunter2",
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        store.apply_provisioning(&sqlly_core::provisioning::provision(None, &vars));
        assert_eq!(store.list().len(), 2);
        let warnings = store.startup_warnings().join("\n");
        assert!(warnings.contains("PLAIN"), "{warnings}");
        assert!(!warnings.contains("SAFE"), "{warnings}");
        assert!(!warnings.contains("hunter2"), "{warnings}");
    }

    fn connection_is_provisioned_in(store: &ConnectionStore, id: Uuid) -> bool {
        store.get(id).is_some_and(|p| is_provisioned(&p))
    }

    #[cfg(unix)]
    #[test]
    fn persisted_store_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = std::env::temp_dir().join(format!("sqlly-test-mode-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        store.add(ConnectionStore::create_sql_login(
            "secure",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        ));

        let mode = std::fs::metadata(&tmp).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn export_bundle_omits_secrets_and_import_assigns_fresh_ids() {
        keyring::mock::install();
        let tmp = std::env::temp_dir().join(format!("sqlly-test-export-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let mut profile = ConnectionStore::create_sql_login(
            "prod",
            "db.example.com",
            1433,
            Some("sales".to_string()),
            "sa",
            "super-secret-password",
            true,
            false,
        );
        let original_id = profile.id.0;
        profile.client = Some("Acme".to_string());
        store.add(profile);
        store.upsert_client(ClientEntity {
            id: Uuid::new_v4(),
            name: "Acme".to_string(),
            color_hex: Some("#123456".to_string()),
            image_path: None,
            safety: SafetyFeatures {
                only_allow_select: true,
                ..SafetyFeatures::default()
            },
        });

        let bundle = store.export_bundle();
        let json = serde_json::to_string_pretty(&bundle).unwrap();
        assert!(export_bundle_json_is_secret_free(&json));
        assert!(!json.contains("super-secret-password"));
        assert!(!json.contains("secret_ref"));

        let target = ConnectionStore::from_path(tmp.with_extension("import-target.json"));
        let imported = target.import_bundle(&bundle);
        assert_eq!(imported, 1);
        let profiles = target.list();
        assert_eq!(profiles.len(), 1);
        assert_ne!(profiles[0].id.0, original_id);
        assert_eq!(profiles[0].client.as_deref(), Some("Acme"));
        assert_eq!(
            target
                .clients()
                .iter()
                .find(|client| client.name == "Acme")
                .map(|client| client.safety.only_allow_select),
            Some(true)
        );
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(tmp.with_extension("import-target.json"));
    }

    #[test]
    fn import_bundle_merges_entities_by_name_without_overwriting_profile_ids() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-import-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let existing = ConnectionStore::create_sql_login(
            "existing",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        );
        let existing_id = existing.id.0;
        store.add(existing);

        let mut incoming = store.export_bundle();
        incoming.profiles[0].name = "imported".to_string();
        incoming.clients.push(sqlly_core::ExportedClientEntity {
            name: "Shared".to_string(),
            color_hex: Some("#abcdef".to_string()),
            image_path: None,
            safety: sqlly_core::ExportedSafetyFeatures {
                use_confirmation_dialog: true,
                ..sqlly_core::ExportedSafetyFeatures::default()
            },
        });

        let imported = store.import_bundle(&incoming);
        assert_eq!(imported, 1);
        assert_eq!(store.list().len(), 2);
        assert_eq!(store.get(existing_id).unwrap().name, "existing");
        assert!(
            store
                .clients()
                .iter()
                .any(|client| client.name == "Shared" && client.safety.use_confirmation_dialog)
        );
        let _ = std::fs::remove_file(&tmp);
    }

    // https://github.com/qishibo/AnotherRedisDesktopManager/issues/1363
    #[test]
    fn credential_import_adds_connections_and_keeps_the_saved_ones() {
        let tmp = std::env::temp_dir().join(format!("sqlly-test-cred-import-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let saved = ConnectionStore::create_sql_login(
            "saved",
            "localhost",
            1433,
            None,
            "sa",
            "pwd",
            true,
            false,
        );
        let saved_id = saved.id.0;
        store.add(saved);

        let incoming = ConnectionStore::create_sql_login(
            "imported",
            "db.example.com",
            5432,
            None,
            "app",
            "pwd",
            true,
            false,
        );
        let incoming_id = incoming.id.0;
        store
            .apply_credential_import(SecuredCredentialImport {
                profiles: vec![incoming],
                ..SecuredCredentialImport::default()
            })
            .unwrap();
        // An empty import changes nothing either.
        store
            .apply_credential_import(SecuredCredentialImport::default())
            .unwrap();

        let ids: Vec<_> = store.list().iter().map(|p| p.id.0).collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert!(ids.contains(&saved_id), "the saved connection survived");
        assert!(ids.contains(&incoming_id));
        assert_eq!(store.get(saved_id).unwrap().name, "saved");
        let _ = std::fs::remove_file(&tmp);
    }

    /// Connecting replaces a reference to the credential store with the
    /// password itself. That is still the same tunnel.
    #[test]
    fn loaded_passwords_are_not_another_way() {
        use sqlly_core::{SshAuth, SshHop, SshTunnelConfig};
        let secret = |provider, key: &str| SecretRef {
            provider,
            key: key.into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let mut saved = ConnectionProfile::sql_login(
            "shop",
            "localhost",
            "ann",
            secret(SecretProvider::InMemory, "k"),
        );
        let hop = |host: &str, password: &str| SshTunnelConfig {
            target: SshHop {
                host: host.into(),
                port: 22,
                username: "ann".into(),
                auth: SshAuth::Password {
                    secret_ref: secret(SecretProvider::InMemory, password),
                },
            },
            jump: None,
            keepalive: Default::default(),
        };
        // From before `transport` existed.
        saved.ssh_tunnel = Some(hop("bastion", "reference"));
        store.add(saved.clone());
        let mut held = saved.clone();
        held.ssh_tunnel = Some(hop("bastion", "the password"));
        assert!(store.current(&held).is_some());
        held.transport = held.inline_transport();
        assert!(store.current(&held).is_some());
        held.transport.ssh = Some(hop("elsewhere", "the password"));
        assert!(store.current(&held).is_none());
    }

    /// The hint of a relay is only advice.
    #[test]
    fn another_relay_device_or_pair_leads_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut saved = ConnectionProfile::sql_login("shop", "db", "ann", secret);
        let through =
            |device: &str, pair: &str, hint: Option<&str>| sqlly_core::ConnectionRoute::ViaRelay {
                relay_device_id: device.into(),
                pair_id: pair.into(),
                relay_hint: hint.map(Into::into),
            };
        saved.route = through("a", "pair", None);
        store.add(saved.clone());
        for (route, same) in [
            (through("a", "pair", None), true),
            (through("a", "pair", Some("near")), true),
            (through("b", "pair", None), false),
            (through("a", "pair2", None), false),
            (sqlly_core::ConnectionRoute::Direct, false),
        ] {
            let mut held = saved.clone();
            held.route = route;
            assert_eq!(store.current(&held).is_some(), same, "{:?}", held.route);
        }
    }

    #[test]
    fn another_sqlite_file_is_another_database() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let secret = SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        };
        let mut saved = ConnectionProfile::sql_login("shop", "", "", secret);
        saved.database_type = sqlly_core::DatabaseType::Sqlite;
        saved.database = Some("/data/shop.db".into());
        store.add(saved.clone());
        assert!(store.current(&saved).is_some());
        let mut held = saved.clone();
        held.database = Some("/data/other.db".into());
        assert!(store.current(&held).is_none());
        // With the file in `server`, the database is only the one in use.
        saved.server = "/data/shop.db".into();
        store.update(saved.id.0, saved.clone());
        held.server = saved.server.clone();
        assert!(store.current(&held).is_some());
    }

    #[test]
    fn tunnel_profile_upsert_persists_and_remove_clears_references() {
        use sqlly_core::connection::{SshAuth, SshHop, SshTunnelConfig, TransportChain};

        let tmp = std::env::temp_dir().join(format!("sqlly-tunnel-profiles-{}", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);
        let profile_id = Uuid::new_v4();
        let tunnel_id = Uuid::new_v4();
        let mut connection = ConnectionProfile::sql_login(
            "db",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "pw".to_string(),
            },
        );
        connection.id = ConnectionId(profile_id);
        connection.tunnel_profile = Some(tunnel_id);
        store.add(connection);

        let tunnel = TunnelProfile {
            id: tunnel_id,
            name: "bastion".to_string(),
            chain: TransportChain {
                proxy: None,
                ssh: Some(SshTunnelConfig {
                    target: SshHop {
                        host: "jump".to_string(),
                        port: 22,
                        username: "u".to_string(),
                        auth: SshAuth::Agent,
                    },
                    jump: None,
                    keepalive: Default::default(),
                }),
                kube: None,
                ssm: None,
            },
        };
        store.upsert_tunnel_profile(tunnel);
        assert_eq!(store.tunnel_profiles().len(), 1);

        let cleared = store.remove_tunnel_profile(tunnel_id);
        assert_eq!(cleared, 1);
        assert!(store.tunnel_profiles().is_empty());
        assert!(store.get(profile_id).unwrap().tunnel_profile.is_none());

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn remove_with_secrets_deletes_unique_sql_login_and_auth_token_secrets_and_account() {
        keyring::mock::install();
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-rm-unique-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);

        let sql_secret_id = Uuid::new_v4();
        crate::sql_credentials::store_password(sql_secret_id, "sql-secret").unwrap();
        let sql_profile = ConnectionProfile::sql_login(
            "SQL Unique",
            "db.example.com",
            "sa",
            SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: sql_secret_id.to_string(),
            },
        );
        let sql_profile_id = sql_profile.id.0;
        store.add(sql_profile);
        store.upsert_sql_auth_account(SqlAuthAccount {
            id: sql_secret_id,
            name: "SQL Unique".into(),
            username: "sa".into(),
        });

        let token_secret_id = Uuid::new_v4();
        crate::sql_credentials::store_password(token_secret_id, "jwt-token").unwrap();
        let token_profile = ConnectionProfile::auth_token(
            "Turso Unique",
            "shop.turso.io",
            443,
            SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: token_secret_id.to_string(),
            },
        );
        let token_profile_id = token_profile.id.0;
        store.add(token_profile);

        assert!(store.remove_with_secrets(sql_profile_id).is_some());
        assert!(store.get(sql_profile_id).is_none());
        assert_eq!(
            crate::sql_credentials::load_password(sql_secret_id).unwrap(),
            None,
            "deleting a profile must delete its unique SqlLogin keyring entry"
        );
        assert!(
            store.sql_auth_accounts().is_empty(),
            "deleting a profile must remove its orphaned SqlAuthAccount"
        );

        assert!(store.remove_with_secrets(token_profile_id).is_some());
        assert!(store.get(token_profile_id).is_none());
        assert_eq!(
            crate::sql_credentials::load_password(token_secret_id).unwrap(),
            None,
            "deleting a profile must delete its unique AuthToken keyring entry"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn remove_with_secrets_keeps_shared_sql_account_and_shared_tunnel_secrets() {
        keyring::mock::install();
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-rm-shared-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);

        let shared_sql_id = Uuid::new_v4();
        let shared_ssh_id = Uuid::new_v4();
        let unique_sentinel_id = Uuid::new_v4();
        crate::sql_credentials::store_password(shared_sql_id, "shared-sql-pw").unwrap();
        crate::sql_credentials::store_password(shared_ssh_id, "shared-ssh-pw").unwrap();
        crate::sql_credentials::store_password(unique_sentinel_id, "unique-sentinel-pw").unwrap();

        let shared_ssh = sqlly_core::connection::SshTunnelConfig {
            target: sqlly_core::connection::SshHop {
                host: "bastion.example.com".into(),
                port: 22,
                username: "deploy".into(),
                auth: sqlly_core::connection::SshAuth::Password {
                    secret_ref: SecretRef {
                        provider: SecretProvider::MacOsKeychain,
                        key: shared_ssh_id.to_string(),
                    },
                },
            },
            jump: None,
            keepalive: Default::default(),
        };

        let mut profile_a = ConnectionProfile::sql_login(
            "App A",
            "a.example.com",
            "shared_user",
            SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: shared_sql_id.to_string(),
            },
        );
        profile_a.ssh_tunnel = Some(shared_ssh.clone());
        profile_a.transport.ssh = Some(shared_ssh.clone());
        profile_a.redis_sentinel = Some(sqlly_core::RedisSentinelConfig {
            master_name: "mymaster".into(),
            sentinels: vec!["10.0.0.1:26379".into()],
            sentinel_password_ref: Some(SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: unique_sentinel_id.to_string(),
            }),
            prefer_replica_reads: false,
        });
        let id_a = profile_a.id.0;

        let mut profile_b = ConnectionProfile::sql_login(
            "App B",
            "b.example.com",
            "shared_user",
            SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: shared_sql_id.to_string(),
            },
        );
        profile_b.ssh_tunnel = Some(shared_ssh.clone());
        profile_b.transport.ssh = Some(shared_ssh);
        let id_b = profile_b.id.0;

        store.add(profile_a);
        store.add(profile_b);
        store.upsert_sql_auth_account(SqlAuthAccount {
            id: shared_sql_id,
            name: "Shared".into(),
            username: "shared_user".into(),
        });

        // Removing A must keep shared SQL and SSH secrets intact, while still
        // deleting A's unique Sentinel secret.
        assert!(store.remove_with_secrets(id_a).is_some());
        assert_eq!(
            crate::sql_credentials::load_password(shared_sql_id)
                .unwrap()
                .as_deref(),
            Some("shared-sql-pw"),
            "shared SQL account password must survive when another profile still uses it"
        );
        assert_eq!(
            store.sql_auth_accounts().len(),
            1,
            "shared SqlAuthAccount metadata must survive while another profile uses it"
        );
        assert_eq!(
            crate::sql_credentials::load_password(shared_ssh_id)
                .unwrap()
                .as_deref(),
            Some("shared-ssh-pw"),
            "shared SSH secret must survive when another profile still uses it"
        );
        assert_eq!(
            crate::sql_credentials::load_password(unique_sentinel_id).unwrap(),
            None,
            "unshared Sentinel secret must be deleted with its profile"
        );

        // Removing the last referencing profile cleans up the shared secrets too.
        assert!(store.remove_with_secrets(id_b).is_some());
        assert_eq!(
            crate::sql_credentials::load_password(shared_sql_id).unwrap(),
            None
        );
        assert_eq!(
            crate::sql_credentials::load_password(shared_ssh_id).unwrap(),
            None
        );
        assert!(store.sql_auth_accounts().is_empty());

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn cleanup_orphaned_secrets_deletes_secret_when_switching_auth_away_from_sql_login() {
        keyring::mock::install();
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-edit-auth-{}.json", Uuid::new_v4()));
        let store = ConnectionStore::from_path(&tmp);

        let old_secret_id = Uuid::new_v4();
        crate::sql_credentials::store_password(old_secret_id, "old-pw").unwrap();
        let previous = ConnectionProfile::sql_login(
            "Server",
            "sql01.example.com",
            "sa",
            SecretRef {
                provider: SecretProvider::MacOsKeychain,
                key: old_secret_id.to_string(),
            },
        );
        let profile_id = previous.id.0;
        store.add(previous.clone());
        store.upsert_sql_auth_account(SqlAuthAccount {
            id: old_secret_id,
            name: "Server".into(),
            username: "sa".into(),
        });

        let mut updated = previous.clone();
        updated.authentication = AuthenticationType::Integrated;
        store.update(profile_id, updated.clone());
        store.cleanup_orphaned_secrets(&previous, Some(&updated));

        assert_eq!(
            crate::sql_credentials::load_password(old_secret_id).unwrap(),
            None,
            "switching auth away from SqlLogin must delete the unreferenced keyring entry"
        );
        assert!(
            store.sql_auth_accounts().is_empty(),
            "orphaned SqlAuthAccount must be removed when no profile references it"
        );

        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn migrate_in_memory_password_uses_profile_id_deterministically_and_updates_in_place() {
        keyring::mock::install();
        let tmp_a =
            std::env::temp_dir().join(format!("sqlly-test-mig-det-a-{}.json", Uuid::new_v4()));
        let tmp_b =
            std::env::temp_dir().join(format!("sqlly-test-mig-det-b-{}.json", Uuid::new_v4()));
        let profile_id = Uuid::new_v4();

        let make_seeded = |password: &str| {
            let mut profile = ConnectionStore::create_sql_login(
                "Seeded",
                "localhost",
                1433,
                None,
                "sa",
                password,
                true,
                false,
            );
            profile.id = ConnectionId(profile_id);
            ConnectionStoreData {
                version: STORE_VERSION,
                profiles: vec![profile],
                ..ConnectionStoreData::default()
            }
        };

        std::fs::write(
            &tmp_a,
            serde_json::to_string_pretty(&make_seeded("first-password")).unwrap(),
        )
        .unwrap();
        let store_a = ConnectionStore::from_path(&tmp_a);
        let secret_a = store_a
            .get(profile_id)
            .unwrap()
            .authentication
            .secret_ref()
            .unwrap()
            .clone();
        assert_eq!(secret_a.provider, SecretProvider::MacOsKeychain);
        assert_eq!(
            secret_a.key,
            profile_id.to_string(),
            "migrated credential must be keyed deterministically by profile.id"
        );
        assert_eq!(
            crate::sql_credentials::load_password(profile_id)
                .unwrap()
                .as_deref(),
            Some("first-password")
        );

        // Re-seeding a fresh profile folder with the same profile.id must
        // update the same keyring entry in place instead of minting a second one.
        std::fs::write(
            &tmp_b,
            serde_json::to_string_pretty(&make_seeded("second-password")).unwrap(),
        )
        .unwrap();
        let store_b = ConnectionStore::from_path(&tmp_b);
        let secret_b = store_b
            .get(profile_id)
            .unwrap()
            .authentication
            .secret_ref()
            .unwrap()
            .clone();
        assert_eq!(secret_b.provider, SecretProvider::MacOsKeychain);
        assert_eq!(secret_b.key, profile_id.to_string());
        assert_eq!(
            crate::sql_credentials::load_password(profile_id)
                .unwrap()
                .as_deref(),
            Some("second-password")
        );

        let _ = crate::sql_credentials::delete_password(profile_id);
        let _ = std::fs::remove_file(&tmp_a);
        let _ = std::fs::remove_file(&tmp_b);
    }

    #[test]
    fn migrate_in_memory_password_falls_back_to_fresh_uuid_on_account_id_collision() {
        keyring::mock::install();
        let tmp =
            std::env::temp_dir().join(format!("sqlly-test-mig-collide-{}.json", Uuid::new_v4()));
        let colliding_id = Uuid::new_v4();
        crate::sql_credentials::store_password(colliding_id, "existing-account-secret").unwrap();

        let mut profile = ConnectionStore::create_sql_login(
            "Colliding",
            "localhost",
            1433,
            None,
            "new_user",
            "migrated-secret",
            true,
            false,
        );
        profile.id = ConnectionId(colliding_id);
        let data = ConnectionStoreData {
            version: STORE_VERSION,
            profiles: vec![profile],
            sql_auth_accounts: vec![SqlAuthAccount {
                id: colliding_id,
                name: "Existing Account".into(),
                username: "existing_user".into(),
            }],
            ..ConnectionStoreData::default()
        };
        std::fs::write(&tmp, serde_json::to_string_pretty(&data).unwrap()).unwrap();

        let store = ConnectionStore::from_path(&tmp);
        let secret_ref = store
            .get(colliding_id)
            .unwrap()
            .authentication
            .secret_ref()
            .unwrap()
            .clone();
        assert_eq!(secret_ref.provider, SecretProvider::MacOsKeychain);
        let minted = Uuid::parse_str(&secret_ref.key).expect("uuid key");
        assert_ne!(
            minted, colliding_id,
            "must fall back to a fresh UUID when profile.id is already taken by another account"
        );
        assert_eq!(
            crate::sql_credentials::load_password(colliding_id)
                .unwrap()
                .as_deref(),
            Some("existing-account-secret"),
            "colliding existing account's secret must stay untouched"
        );
        assert_eq!(
            crate::sql_credentials::load_password(minted)
                .unwrap()
                .as_deref(),
            Some("migrated-secret")
        );

        let _ = crate::sql_credentials::delete_password(colliding_id);
        let _ = crate::sql_credentials::delete_password(minted);
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod group_tests;

#[cfg(test)]
mod proxied_tests {
    use super::*;
    use sqlly_core::ConnectionProvenance;

    const FILE: &str = r##"{
      "format": "sqlly-credentials",
      "version": 1,
      "clients": [ { "name": "Acme", "color": "#1E88E5" } ],
      "environments": [ { "name": "Production", "color": "#C62828", "safety": { "only_allow_select": true } } ],
      "connections": [
        { "name": "Ops", "engine": "sql-server", "server": "sql01", "client": "Acme",
          "environment": "production",
          "authentication": { "type": "sql-login", "username": "ops", "password": "ops-secret" } }
      ]
    }"##;

    /// The proxy's listing replaces the store wholesale, becomes read-only,
    /// and never reaches disk.
    #[test]
    fn replace_with_proxied_locks_the_store_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let store = ConnectionStore::from_path(&path);
        store.add(ConnectionProfile::sql_login(
            "local",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        ));
        assert!(path.exists());
        let before = std::fs::read_to_string(&path).unwrap();

        let catalog = sqlly_core::credential_proxy::ProxyCatalog::from_credential_text(FILE)
            .unwrap()
            .client_listing();
        store.replace_with_proxied(&catalog);
        assert!(store.is_proxied());

        let profiles = store.list();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "Ops");
        assert_eq!(profiles[0].provenance, ConnectionProvenance::Proxied);
        assert_eq!(store.clients().len(), 1);
        assert_eq!(store.clients()[0].color_hex.as_deref(), Some("#1E88E5"));
        let production = store
            .environments()
            .into_iter()
            .find(|e| e.name == "Production")
            .unwrap();
        assert_eq!(production.color_hex.as_deref(), Some("#C62828"));
        assert!(production.safety.only_allow_select);
        // Built-in environments still fill the gaps.
        assert!(store.environments().iter().any(|e| e.name == "Dev"));

        // Mutators are no-ops and nothing was written.
        let id = profiles[0].id.0;
        store.remove(id);
        assert_eq!(store.list().len(), 1);
        store.add(profiles[0].clone());
        assert_eq!(store.list().len(), 1);
        store.remove_client(store.clients()[0].id);
        assert_eq!(store.clients().len(), 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn override_masking_changes_only_the_masks_and_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let store = ConnectionStore::from_path(&path);
        let profile =
            ConnectionStore::create_sql_login("a", "db", 5432, None, "u", "", true, false);
        let id = profile.id.0;
        store.add(profile);
        store.set_favorite(id, true);
        let include = |store: &ConnectionStore| store.masking(id).unwrap().include.len();
        store.override_masking(id, "Customer No.", true).unwrap();
        assert_eq!(include(&store), 1);
        assert_eq!(include(&ConnectionStore::from_path(&path)), 1);
        assert!(store.get(id).unwrap().favorite);
        let masking = store.override_masking(id, "Customer No.", false).unwrap();
        assert!(masking.include.is_empty());
        assert_eq!(masking.exclude.len(), 1);
        assert_eq!(store.override_masking(Uuid::new_v4(), "x", true), None);
    }

    #[test]
    fn values_of_an_unknown_connection_get_every_connections_masks() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        for (name, column, include) in [
            ("a", "email", true),
            ("b", "phone", true),
            ("c", "email", false),
        ] {
            let mut profile =
                ConnectionStore::create_sql_login(name, "db", 5432, None, "u", "", true, false);
            override_masking(&mut profile.masking, column, include);
            store.add(profile);
        }
        let any = store.masking_of_any();
        assert_eq!(any.include.len(), 2);
        assert!(any.exclude.is_empty());
    }

    /// The connections of a relay proxy cannot be edited, but what somebody
    /// masks stays masked: after a reconnect, and when the credential file
    /// renamed or moved the entry meanwhile, which gives it another id.
    #[test]
    fn masks_stay_in_a_proxied_session() {
        use sqlly_core::credential_proxy::{ProxyCatalog, proxy_profile_id};
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("c.json"));
        let entry = |index: usize, name: &str, server: &str| {
            let mut profile =
                ConnectionStore::create_sql_login(name, server, 5432, None, "u", "", true, false);
            profile.id = proxy_profile_id(index, name);
            profile
        };
        let listing = |profiles: &[ConnectionProfile]| ProxyCatalog {
            profiles: profiles.to_vec(),
            ..Default::default()
        };
        let (ops, crm) = (entry(0, "Ops", "db1"), entry(1, "CRM", "db2"));
        let first = listing(&[ops.clone(), crm.clone()]);
        let patterns = |id: Uuid| -> Vec<String> {
            let masking = store.masking(id).unwrap();
            masking.include.into_iter().map(|r| r.pattern).collect()
        };
        store.replace_with_proxied(&first);
        for column in ["email", "phone", "city"] {
            store.override_masking(ops.id.0, column, true).unwrap();
        }
        store.override_masking(ops.id.0, "city", false).unwrap();
        store.replace_with_proxied(&first);
        assert_eq!(patterns(ops.id.0), ["email", "phone"]);
        assert!(patterns(crm.id.0).is_empty());

        // Moved below the other entry, then renamed.
        let (moved, renamed) = (entry(1, "Ops", "db1"), entry(0, "Operations", "db1"));
        let crm_first = entry(0, "CRM", "db2");
        store.replace_with_proxied(&listing(&[crm_first.clone(), moved.clone()]));
        assert!(patterns(crm_first.id.0).is_empty());
        // The unmasking was for the exact entry; unsure means masked.
        assert_eq!(patterns(moved.id.0), ["email", "phone", "city"]);
        store.replace_with_proxied(&listing(std::slice::from_ref(&renamed)));
        assert_eq!(patterns(renamed.id.0), ["email", "phone", "city"]);
        // Results that still know the old id follow a mask set on the new one.
        store.override_masking(renamed.id.0, "zip", true).unwrap();
        for (id, covered) in [(ops.id.0, true), (crm.id.0, false)] {
            let masking = store.last_masking(id).unwrap();
            let zip = masking.include.iter().any(|rule| rule.pattern == "zip");
            assert_eq!(zip, covered);
        }
        assert!(!dir.path().join("c.json").exists(), "nothing is saved");

        // The same place and name, but another server or database.
        for (server, database) in [("db9", None), ("db1", Some("archive"))] {
            store.replace_with_proxied(&first);
            store.override_masking(ops.id.0, "city", false).unwrap();
            let mut swapped = entry(0, "Ops", server);
            swapped.database = database.map(str::to_string);
            swapped.masking.include.push(sqlly_core::MaskRule {
                pattern: "city".into(),
                scope: sqlly_core::RuleScope::ColumnName,
            });
            store.replace_with_proxied(&listing(std::slice::from_ref(&swapped)));
            assert!(patterns(swapped.id.0).contains(&"city".to_string()));
        }
    }

    /// Select-only is the choice both forms show; a Lance connection's runtime
    /// read-only flag only repeats it.
    #[test]
    fn only_clearing_select_only_makes_a_former_lance_connection_writable() {
        let engine = sqlly_core::DatabaseType::Lance;
        let lance = ConnectionProfile::lance_local("files", "/data/files.lance", engine).unwrap();
        assert!(lance.block_all_but_select && lance.enforce_read_only);
        let postgres = |select_only: bool| {
            let mut profile =
                ConnectionStore::create_sql_login("pg", "db", 5432, None, "u", "", true, false);
            profile.database_type = sqlly_core::DatabaseType::Postgres;
            profile.block_all_but_select = select_only;
            profile
        };
        for form in [ProfileForm::Dialog, ProfileForm::Inline] {
            let mut cleared = postgres(false);
            carry_hidden_fields(form, &mut cleared, &lance);
            assert!(!cleared.block_all_but_select && !cleared.enforce_read_only);
            let mut kept = postgres(true);
            carry_hidden_fields(form, &mut kept, &lance);
            assert!(kept.block_all_but_select);
            // Read-only that no form shows stays.
            let mut hidden = lance.clone();
            hidden.block_all_but_select = false;
            let mut source = postgres(true);
            source.enforce_read_only = true;
            for source in [&hidden, &source] {
                let mut profile = postgres(false);
                carry_hidden_fields(form, &mut profile, source);
                assert!(profile.enforce_read_only);
            }
        }
    }
}

/// Whether both go through the same tunnel, whatever its passwords are.
pub(crate) fn same_hops(one: &TransportChain, other: &TransportChain) -> bool {
    hops_text(one) == hops_text(other)
}

/// Where a connection leads, who it signs in as and what decides where a bare
/// name points, for telling whether two are the same. `None` when its saved
/// tunnel is not there, which is never the same as another. Names, settings,
/// passwords and tokens are not in it, nor is the database, unless it is the
/// file.
pub(crate) fn server_and_login(profile: &ConnectionProfile) -> Option<String> {
    use sqlly_core::WarehouseSettings;
    // Looked up as it will be when the connection opens.
    let mut way = profile.clone();
    ConnectionStore::resolve_tunnel_profile(&mut way).ok()?;
    let server = profile.server.trim();
    let names = match &profile.warehouse {
        Some(WarehouseSettings::Snowflake(own)) => (own.schema.as_deref(), own.role.as_deref()),
        Some(WarehouseSettings::BigQuery(own)) => (
            own.default_dataset.as_deref(),
            Some(own.billing_project.as_str()),
        ),
        Some(WarehouseSettings::Databricks(own)) => (own.schema.as_deref(), None),
        Some(WarehouseSettings::Redshift(_)) | None => (None, None),
    };
    let account = profile.entra_account.as_ref();
    let mut parts = serde_json::json!([
        server,
        profile.port,
        server.is_empty().then_some(&profile.database),
        // Found out after connecting, if at all.
        (!profile.engine_auto_detect).then_some(&profile.database_type),
        crate::service_router::relay_way(profile),
        names,
        profile.startup_sql,
        profile.clickhouse_native_port,
        profile.redis_sentinel,
        profile.redis_cluster,
        profile.redis_entra_user,
        profile.lance_remote,
        profile.oracle_options,
        profile.authentication,
        account.map(|account| (&account.account_id, &account.tenant_id)),
    ]);
    // The roles of a semantic model decide which rows come back.
    let view = profile.semantic_model.as_ref();
    let view = view.filter(|view| **view != sqlly_core::SemanticModelSettings::default());
    if let (Some(view), Some(parts)) = (view, parts.as_array_mut()) {
        parts.push(serde_json::json!(view));
    }
    without_secrets(&mut parts);
    // Startup SQL can hold a password, so only a hash of it all is kept.
    let text = format!("{parts} {}", hops_text(&way.inline_transport()));
    let hash = <sha2::Sha256 as sha2::Digest>::digest(text.as_bytes());
    Some(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn without_secrets(value: &mut serde_json::Value) {
    use serde_json::Value;
    match value {
        Value::Object(fields) => {
            fields.retain(|name, _| !name.ends_with("_ref") && !name.ends_with("Ref"));
            fields.values_mut().for_each(without_secrets);
        }
        Value::Array(items) => items.iter_mut().for_each(without_secrets),
        _ => {}
    }
}

#[cfg(test)]
mod server_and_login_tests {
    use super::*;

    #[test]
    fn only_the_server_and_the_login_count() {
        let login = |username: &str, key: &str| AuthenticationType::SqlLogin {
            username: username.into(),
            secret_ref: SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: key.into(),
            },
        };
        let mut shop = ConnectionProfile::sql_login(
            "Shop",
            "db1",
            "sa",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        shop.authentication = login("sa", "zebrafinch-1");
        let key = server_and_login(&shop).expect("a way");
        assert!(!key.contains("zebrafinch"), "{key}");

        let same: [fn(&mut ConnectionProfile); 4] = [
            |p| p.name = "Shop 2".into(),
            |p| p.timeout_seconds += 5,
            |p| p.runtime_entra_access_token = Some("zebrafinch-2".into()),
            |p| p.database = Some("hr".into()),
        ];
        for change in same {
            let mut other = shop.clone();
            change(&mut other);
            assert_eq!(server_and_login(&other).expect("a way"), key);
        }
        let mut other = shop.clone();
        other.authentication = login("sa", "zebrafinch-3");
        assert_eq!(server_and_login(&other).expect("a way"), key);

        other.authentication = login("app", "zebrafinch-1");
        assert_ne!(server_and_login(&other).expect("a way"), key);
        let elsewhere: [fn(&mut ConnectionProfile); 3] = [
            |p| p.server = "db2".into(),
            |p| p.port += 1,
            |p| p.authentication = AuthenticationType::Integrated,
        ];
        for change in elsewhere {
            let mut other = shop.clone();
            change(&mut other);
            assert_ne!(server_and_login(&other).expect("a way"), key);
        }
    }

    #[test]
    fn what_moves_a_bare_name_counts() {
        use sqlly_core::ConnectionRoute;
        use sqlly_core::warehouse::*;
        let base = ConnectionProfile::sql_login(
            "Shop",
            "db1",
            "sa",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        let with = |change: &dyn Fn(&mut ConnectionProfile)| {
            let mut profile = base.clone();
            change(&mut profile);
            server_and_login(&profile).expect("a way")
        };
        let bigquery = |project: &str, dataset: &str, cents: Option<u32>| {
            let settings = BigQuerySettings {
                billing_project: project.into(),
                default_dataset: Some(dataset.into()),
                cents_per_tib: cents,
                ..Default::default()
            };
            with(&|p| p.warehouse = Some(WarehouseSettings::BigQuery(settings.clone())))
        };
        assert_eq!(
            bigquery("a", "prod", None),
            bigquery("a", "prod", Some(500))
        );
        assert_ne!(bigquery("a", "prod", None), bigquery("a", "test", None));
        assert_ne!(bigquery("a", "prod", None), bigquery("b", "prod", None));
        let snowflake = |schema: &str, role: &str, tag: Option<String>| {
            let settings = SnowflakeSettings {
                schema: Some(schema.into()),
                role: Some(role.into()),
                query_tag: tag,
                ..Default::default()
            };
            with(&|p| p.warehouse = Some(WarehouseSettings::Snowflake(settings.clone())))
        };
        assert_eq!(
            snowflake("s", "r", None),
            snowflake("s", "r", Some("t".into()))
        );
        assert_ne!(snowflake("s", "r", None), snowflake("s2", "r", None));
        assert_ne!(snowflake("s", "r", None), snowflake("s", "r2", None));
        let databricks = |schema: &str, starts: bool| {
            let settings = DatabricksSettings {
                schema: Some(schema.into()),
                start_without_asking: starts,
                ..Default::default()
            };
            with(&|p| p.warehouse = Some(WarehouseSettings::Databricks(settings.clone())))
        };
        assert_eq!(databricks("s", false), databricks("s", true));
        assert_ne!(databricks("s", false), databricks("s2", false));

        let relay = |device: &str, hint: Option<String>| {
            with(&|p| {
                p.route = ConnectionRoute::ViaRelay {
                    relay_device_id: device.into(),
                    pair_id: "pair".into(),
                    relay_hint: hint.clone(),
                }
            })
        };
        assert_eq!(relay("d", None), relay("d", Some("near".into())));
        assert_ne!(relay("d", None), relay("d2", None));
        assert_ne!(relay("d", None), with(&|_| {}));

        assert_ne!(
            with(&|_| {}),
            with(&|p| p.startup_sql = Some("USE hr".into()))
        );
        let detected = |engine| {
            with(&|p| {
                p.engine_auto_detect = true;
                p.database_type = engine;
            })
        };
        assert_eq!(
            detected(sqlly_core::DatabaseType::Redis),
            detected(sqlly_core::DatabaseType::Valkey)
        );
    }

    #[test]
    fn the_view_of_a_semantic_model_counts() {
        use sqlly_core::SemanticModelSettings;
        let mut model = ConnectionProfile::sql_login(
            "Sales",
            "http://127.0.0.1:1/olap/msmdpump.dll",
            "ann",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        model.database_type = sqlly_core::DatabaseType::AnalysisServices;
        let mut seen_as = |view| {
            model.semantic_model = view;
            server_and_login(&model).expect("a way")
        };
        let whole = seen_as(None);
        assert_eq!(seen_as(Some(SemanticModelSettings::default())), whole);
        let west = seen_as(SemanticModelSettings::from_text("West", ""));
        let east = seen_as(SemanticModelSettings::from_text("East", ""));
        let bob = seen_as(SemanticModelSettings::from_text("", "bob"));
        let mut all = vec![whole, west, east, bob];
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 4);
    }

    #[test]
    fn a_tunnel_that_is_gone_leads_nowhere() {
        let mut shop = ConnectionProfile::sql_login(
            "Shop",
            "db1",
            "sa",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        shop.tunnel_profile = Some(uuid::Uuid::new_v4());
        assert_eq!(server_and_login(&shop), None);
    }
}

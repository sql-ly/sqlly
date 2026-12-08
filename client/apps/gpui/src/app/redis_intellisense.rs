//! Command IntelliSense state for Redis connections: the vocabulary each
//! server answered (`SQLLY.COMMANDS`, or the bundled snapshot until it
//! does), the key names the explorer last scanned per logical database,
//! the names the server provides for argument slots (configuration
//! parameters, ACL users, channels, stream groups, search indexes, cluster
//! nodes and the keys behind a typed prefix), and the push of all of it
//! into every editor tab.
//!
//! This is the command-engine counterpart of the data-model cache in
//! `completion_cache.rs`: a Redis profile has no schema to pull, so
//! `connect_data_model` / `load_data_model` route here instead.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use gpui::{AppContext as _, Context};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_intel::redis_complete::{
    AclRules, CommandVocabulary, DetailRequest, KnownKey, RedisKeyIndex, ValueCatalog,
    ValueRequest, ValueSet, VocabularySource, bundled,
};

use super::AppView;
use crate::tool_dialog::{ToolDialogContext, ToolQueryOutcome};

/// `SQLLY.COMMANDS` answers one row per command; Redis Stack lists ~400,
/// so this cap only guards a runaway server.
const COMMANDS_ROW_CAP: usize = 4_000;

/// Everything an editor needs to complete on one Redis connection.
#[derive(Debug, Clone)]
pub struct RedisCompletionContext {
    pub vocabulary: Arc<CommandVocabulary>,
    pub keys: Arc<RedisKeyIndex>,
    /// The logical database the tab is on (`"0"`), which picks the key
    /// names offered.
    pub database: String,
    /// The connection is pinned to Redis Cluster, so the editor's live
    /// checks flag what a cluster refuses.
    pub cluster: bool,
    /// The names the server provides for argument slots (see [`ValueSet`]).
    pub values: Arc<ValueCatalog>,
    /// FalkorDB graphs with their sampled schema, for Cypher completion
    /// inside `GRAPH.QUERY` lines (empty without the module).
    pub graphs: Arc<Vec<sqlly_lang::graph::PropertyGraph>>,
}

impl Default for RedisCompletionContext {
    fn default() -> Self {
        Self {
            vocabulary: bundled_vocabulary(),
            keys: Arc::new(RedisKeyIndex::new()),
            database: "0".to_string(),
            cluster: false,
            values: Arc::new(ValueCatalog::default()),
            graphs: Arc::new(Vec::new()),
        }
    }
}

/// The bundled snapshot behind one shared `Arc`, so every editor and
/// profile without a server answer points at the same parse.
pub fn bundled_vocabulary() -> Arc<CommandVocabulary> {
    static SHARED: OnceLock<Arc<CommandVocabulary>> = OnceLock::new();
    SHARED.get_or_init(|| Arc::new(bundled().clone())).clone()
}

/// True when the profile is pinned to Redis Cluster (an automatic connection
/// is not flagged until it is pinned).
pub(super) fn is_pinned_cluster(profile: &ConnectionProfile) -> bool {
    profile
        .redis_cluster
        .as_ref()
        .is_some_and(|c| c.mode == sqlly_core::redis_cluster::RedisClusterMode::Cluster)
}

/// Per-profile vocabulary and key index, kept for the session.
#[derive(Debug, Default)]
pub struct RedisIntelliSenseState {
    vocabularies: HashMap<uuid::Uuid, Arc<CommandVocabulary>>,
    keys: HashMap<uuid::Uuid, Arc<RedisKeyIndex>>,
    values: HashMap<uuid::Uuid, Arc<ValueCatalog>>,
    /// What each server calls itself, as in `Redis 7.4.7`.
    server_versions: HashMap<uuid::Uuid, String>,
    /// Profiles whose server did not list its commands this session.
    refused: HashSet<uuid::Uuid>,
    graphs: HashMap<uuid::Uuid, Arc<Vec<sqlly_lang::graph::PropertyGraph>>>,
    in_flight: HashSet<uuid::Uuid>,
    graphs_in_flight: HashSet<uuid::Uuid>,
    /// Profiles whose server-wide lists (ACL rules, server version,
    /// configuration parameters, users, channels, indexes …) were asked
    /// for on this connection: a database switch does not ask again.
    server_lists: HashSet<uuid::Uuid>,
    /// Profiles whose server refused `ACL WHOAMI` / `ACL LIST`; only the
    /// refresh button asks again.
    acl_refused: HashSet<uuid::Uuid>,
}

/// The server-wide lists loaded when a Redis connection opens, with the
/// lookup that fills each and the column its names come from. A refusal
/// (an ACL rule) only means that list stays empty.
const VALUE_SETS: &[(&str, ValueSet, &str, &str)] = &[
    (
        "configuration parameters",
        ValueSet::ConfigParameter,
        "CONFIG GET *",
        "parameter",
    ),
    ("ACL users", ValueSet::AclUser, "ACL USERS", ""),
    ("ACL categories", ValueSet::AclCategory, "ACL CAT", ""),
    ("channels", ValueSet::Channel, "PUBSUB CHANNELS", ""),
    (
        "search indexes",
        ValueSet::SearchIndex,
        "SQLLY.INDEXES",
        "index",
    ),
    (
        "databases",
        ValueSet::Database,
        "SQLLY.DATABASES",
        "database_name",
    ),
    (
        "cluster nodes",
        ValueSet::ClusterNode,
        "SQLLY.TOPOLOGY",
        "dial_address",
    ),
];

impl RedisIntelliSenseState {
    /// The context for `profile`: its server vocabulary when one arrived,
    /// else the bundle; its scanned keys; the profile's database.
    pub fn context_for(&self, profile: &ConnectionProfile) -> Arc<RedisCompletionContext> {
        Arc::new(RedisCompletionContext {
            vocabulary: self
                .vocabularies
                .get(&profile.id.0)
                .cloned()
                .unwrap_or_else(bundled_vocabulary),
            keys: self
                .keys
                .get(&profile.id.0)
                .cloned()
                .unwrap_or_else(|| Arc::new(RedisKeyIndex::new())),
            database: profile.database.clone().unwrap_or_else(|| "0".to_string()),
            cluster: is_pinned_cluster(profile),
            values: self
                .values
                .get(&profile.id.0)
                .cloned()
                .unwrap_or_else(|| Arc::new(ValueCatalog::default())),
            graphs: self
                .graphs
                .get(&profile.id.0)
                .cloned()
                .unwrap_or_else(|| Arc::new(Vec::new())),
        })
    }

    /// Give `profile` a catalog for its server-provided names, the first
    /// time this session needs one.
    fn ensure_values(&mut self, profile_id: uuid::Uuid) {
        self.values.entry(profile_id).or_default();
    }

    /// The catalog that fills argument slots on `profile`, when one is
    /// installed.
    pub fn values_for(&self, profile_id: uuid::Uuid) -> Option<Arc<ValueCatalog>> {
        self.values.get(&profile_id).cloned()
    }

    /// Replace the profile's sampled FalkorDB graphs.
    pub fn set_graphs(
        &mut self,
        profile_id: uuid::Uuid,
        graphs: Vec<sqlly_lang::graph::PropertyGraph>,
    ) {
        self.graphs.insert(profile_id, Arc::new(graphs));
    }

    pub fn has_vocabulary(&self, profile_id: uuid::Uuid) -> bool {
        self.vocabularies.contains_key(&profile_id)
    }

    pub fn set_vocabulary(&mut self, profile_id: uuid::Uuid, vocabulary: CommandVocabulary) {
        self.refused.remove(&profile_id);
        self.vocabularies.insert(profile_id, Arc::new(vocabulary));
    }

    /// Drop the vocabulary so the next connect asks the server again.
    /// False while a fetch is in flight (that one lands on its own).
    fn forget_vocabulary(&mut self, profile_id: uuid::Uuid) -> bool {
        if self.in_flight.contains(&profile_id) {
            return false;
        }
        self.vocabularies.remove(&profile_id);
        self.refused.remove(&profile_id);
        true
    }

    pub fn refuse_vocabulary(&mut self, profile_id: uuid::Uuid) {
        self.vocabularies.remove(&profile_id);
        self.refused.insert(profile_id);
    }

    /// Record what a profile's server calls itself; `None` clears it.
    pub fn set_server_version(&mut self, profile_id: uuid::Uuid, version: Option<String>) {
        match version {
            Some(version) => {
                self.server_versions.insert(profile_id, version);
            }
            None => {
                self.server_versions.remove(&profile_id);
            }
        }
    }

    /// What the status bar says about a Redis profile's command help:
    /// `None` until the server answered or refused.
    pub fn command_source(
        &self,
        profile_id: uuid::Uuid,
    ) -> Option<crate::status_bar::RedisCommandsChip> {
        use crate::status_bar::RedisCommandsChip;
        if let Some(vocabulary) = self.vocabularies.get(&profile_id) {
            return Some(match vocabulary.source {
                VocabularySource::Bundled => RedisCommandsChip::Bundled {
                    version: self.server_versions.get(&profile_id).cloned(),
                },
                VocabularySource::Server { command_count } => RedisCommandsChip::Server {
                    command_count,
                    version: self.server_versions.get(&profile_id).cloned(),
                },
            });
        }
        self.refused
            .contains(&profile_id)
            .then_some(RedisCommandsChip::Bundled {
                version: self.server_versions.get(&profile_id).cloned(),
            })
    }

    /// Fold a scan's keys into the profile's index for `database`.
    pub fn merge_keys(
        &mut self,
        profile_id: uuid::Uuid,
        database: &str,
        keys: impl IntoIterator<Item = KnownKey>,
    ) {
        let index = self.keys.entry(profile_id).or_default();
        Arc::make_mut(index).merge(database, keys);
    }

    fn begin_fetch(&mut self, profile_id: uuid::Uuid) -> bool {
        self.in_flight.insert(profile_id)
    }

    fn end_fetch(&mut self, profile_id: uuid::Uuid) {
        self.in_flight.remove(&profile_id);
    }

    /// True when the server-wide lists should be asked for now: the first
    /// connect of the profile, or `force` (the refresh button, which also
    /// forgets an ACL refusal). False while they are loaded or loading.
    fn begin_server_lists(&mut self, profile_id: uuid::Uuid, force: bool) -> bool {
        if force {
            self.server_lists.remove(&profile_id);
            self.acl_refused.remove(&profile_id);
        }
        self.server_lists.insert(profile_id)
    }

    /// The profile's connection closed: lookups still running will not
    /// answer, so nothing stays marked in flight, and the next connect
    /// asks for the server-wide lists again.
    pub fn disconnected(&mut self, profile_id: uuid::Uuid) {
        self.in_flight.remove(&profile_id);
        self.graphs_in_flight.remove(&profile_id);
        self.server_lists.remove(&profile_id);
        if let Some(catalog) = self.values.get(&profile_id) {
            catalog.cancel_pending();
        }
    }

    /// The profile was deleted: drop everything kept for it.
    pub fn forget_profile(&mut self, profile_id: uuid::Uuid) {
        self.disconnected(profile_id);
        self.vocabularies.remove(&profile_id);
        self.keys.remove(&profile_id);
        self.values.remove(&profile_id);
        self.server_versions.remove(&profile_id);
        self.refused.remove(&profile_id);
        self.graphs.remove(&profile_id);
        self.acl_refused.remove(&profile_id);
    }

    /// The profile whose catalog this is, when it is still installed.
    fn profile_of_catalog(&self, catalog: &Arc<ValueCatalog>) -> Option<uuid::Uuid> {
        self.values
            .iter()
            .find(|(_, c)| Arc::ptr_eq(c, catalog))
            .map(|(id, _)| *id)
    }
}

/// The lookup that fills a server-wide list, and the column its names
/// come from.
fn value_set_lookup(set: ValueSet) -> Option<(&'static str, &'static str, &'static str)> {
    VALUE_SETS
        .iter()
        .find(|(_, s, _, _)| *s == set)
        .map(|(what, _, sql, column)| (*what, *sql, *column))
}

/// Parse a `SQLLY.COMMANDS` outcome into a vocabulary; `None` when the
/// server refused `COMMAND` or answered nothing (the bundle stays).
pub fn vocabulary_from_outcome(outcome: &ToolQueryOutcome) -> Option<CommandVocabulary> {
    if outcome.error.is_some() {
        return None;
    }
    let set = outcome.sets.first()?;
    CommandVocabulary::from_server_rows(set.rows.iter().filter_map(|row| {
        match (row.first()?, row.get(1)?, row.get(2)?) {
            (CellValue::String(name), CellValue::String(docs), CellValue::String(info)) => {
                Some((name.as_str(), docs.as_str(), info.as_str()))
            }
            _ => None,
        }
    }))
}

/// The names in `column` of an outcome's first set (its first column when
/// `column` is empty); `None` when the server refused or answered nothing.
fn strings_from_outcome(outcome: &ToolQueryOutcome, column: &str) -> Option<Vec<String>> {
    if outcome.error.is_some() {
        return None;
    }
    strings_from_outcome_set(outcome.sets.first()?, column)
}

/// The walk behind key-name completion: the keys starting with the typed
/// `prefix`, which is literal text, so its glob characters (`*`, `?`, `[`, `]`, backslash) are
/// escaped rather than read as a pattern.
fn key_completion_command(prefix: &str) -> String {
    format!(
        "SQLLY.KEYS {} 100",
        sqlly_intel::query::safety::redis::quote_argument(
            crate::schema_tree::redis::prefix_pattern(prefix).as_bytes()
        )
    )
}

/// The `(key, type)` rows of a `SQLLY.KEYS` outcome.
fn keys_from_outcome(outcome: &ToolQueryOutcome) -> Option<Vec<KnownKey>> {
    let names = strings_from_outcome(outcome, "key")?;
    let set = outcome.sets.first()?;
    let kind = set.columns.iter().position(|c| c.name == "type");
    Some(
        names
            .into_iter()
            .enumerate()
            .map(|(row, name)| KnownKey {
                name,
                kind: kind
                    .and_then(|index| set.rows.get(row).and_then(|r| r.get(index)))
                    .and_then(|cell| match cell {
                        CellValue::String(kind) => Some(kind.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "unknown".to_string()),
            })
            .collect(),
    )
}

/// What the server calls itself, `product version`, from the first row of
/// `SQLLY.SERVERINFO`; `None` when the server refused or answered nothing.
fn server_version_from_outcome(outcome: &ToolQueryOutcome) -> Option<String> {
    if outcome.error.is_some() {
        return None;
    }
    let set = outcome.sets.first()?;
    let field = |name: &str| {
        let index = set.columns.iter().position(|c| c.name == name)?;
        match set.rows.first()?.get(index)? {
            CellValue::String(value) => Some(value.trim().to_string()),
            _ => None,
        }
    };
    let product = field("product").filter(|product| !product.is_empty());
    let version = field("version").filter(|version| !version.is_empty());
    match (product, version) {
        (Some(product), Some(version)) => Some(format!("{product} {version}")),
        (product, version) => product.or(version),
    }
}

/// The rules `ACL LIST` prints for the user `ACL WHOAMI` names, from the
/// two result sets of that script; `None` when either answer is missing.
fn acl_rules_from_outcome(outcome: &ToolQueryOutcome) -> Option<AclRules> {
    if outcome.error.is_some() {
        return None;
    }
    let user = strings_from_outcome_set(outcome.sets.first()?, "")?;
    let lines = strings_from_outcome_set(outcome.sets.get(1)?, "value")?;
    AclRules::from_acl_list(&lines, user.first()?)
}

/// The strings in `column` of one result set (its first column when
/// `column` is empty).
fn strings_from_outcome_set(
    set: &crate::tool_dialog::ToolQuerySet,
    column: &str,
) -> Option<Vec<String>> {
    let index = if column.is_empty() {
        0
    } else {
        set.columns.iter().position(|c| c.name == column)?
    };
    Some(
        set.rows
            .iter()
            .filter_map(|row| match row.get(index)? {
                CellValue::String(value) => Some(value.clone()),
                CellValue::I64(value) => Some(value.to_string()),
                _ => None,
            })
            .collect(),
    )
}

/// The logical database a lookup reads, when it reads one (a server-wide
/// list does not).
fn request_database(request: &ValueRequest) -> Option<&str> {
    match request {
        ValueRequest::Keys { database, .. }
        | ValueRequest::StreamGroups { database, .. }
        | ValueRequest::StreamConsumers { database, .. } => Some(database),
        ValueRequest::Detail(DetailRequest::Contents { database, .. })
        | ValueRequest::Detail(DetailRequest::Peek { database, .. }) => Some(database),
        ValueRequest::Global(_) | ValueRequest::Detail(DetailRequest::Functions) => None,
    }
}

/// The read-only command that answers a lookup, with its row cap.
fn value_request_command(request: &ValueRequest) -> Option<(String, usize)> {
    let quote = |text: &str| sqlly_intel::query::safety::redis::quote_argument(text.as_bytes());
    Some(match request {
        ValueRequest::Keys { prefix, .. } => (key_completion_command(prefix), 100),
        ValueRequest::StreamGroups { key, .. } => (format!("SQLLY.XGROUPS {}", quote(key)), 100),
        ValueRequest::StreamConsumers { key, group, .. } => (
            format!("XINFO CONSUMERS {} {}", quote(key), quote(group)),
            100,
        ),
        ValueRequest::Global(set) => {
            let (_, sql, _) = value_set_lookup(*set)?;
            (sql.to_string(), 4_000)
        }
        // Run by `run_redis_detail_request`.
        ValueRequest::Detail(_) => return None,
    })
}

/// File a lookup's answer into the catalog; false when the server refused
/// or answered nothing usable (the caller remembers the failure).
fn file_value_answer(
    catalog: &ValueCatalog,
    request: &ValueRequest,
    database: &str,
    outcome: &ToolQueryOutcome,
) -> bool {
    match request {
        ValueRequest::Keys { prefix, .. } => keys_from_outcome(outcome)
            .map(|keys| catalog.set_keys(database, prefix, keys))
            .is_some(),
        ValueRequest::StreamGroups { key, .. } => strings_from_outcome(outcome, "group")
            .map(|groups| catalog.set_scoped(database, key, None, groups))
            .is_some(),
        ValueRequest::StreamConsumers { key, group, .. } => strings_from_outcome(outcome, "name")
            .map(|consumers| catalog.set_scoped(database, key, Some(group), consumers))
            .is_some(),
        ValueRequest::Global(set) => value_set_lookup(*set)
            .and_then(|(_, _, column)| strings_from_outcome(outcome, column))
            .map(|names| catalog.replace(*set, names))
            .is_some(),
        ValueRequest::Detail(_) => false,
    }
}

impl AppView {
    /// The completion context for the active Redis profile (bundled
    /// vocabulary and no keys when nothing is connected).
    pub(super) fn redis_completion_context(&self) -> Arc<RedisCompletionContext> {
        match &self.active_profile {
            Some(profile) if profile.database_type.is_command_engine() => {
                self.redis_intellisense.context_for(profile)
            }
            _ => Arc::new(RedisCompletionContext::default()),
        }
    }

    /// What the live Redis checks need to know about the active
    /// connection: cluster refusals apply, and commands its ACL user may
    /// not run are flagged.
    pub(super) fn redis_diagnostics_options(
        &self,
    ) -> sqlly_intel::redis_complete::DiagnosticsOptions {
        let context = self.redis_completion_context();
        sqlly_intel::redis_complete::DiagnosticsOptions {
            cluster: context.cluster,
            acl: context.values.acl_rules(),
            caret_line: None,
        }
    }

    /// Push the active profile's context to every editor tab.
    pub(super) fn push_redis_completion_to_editors(&mut self, cx: &mut Context<Self>) {
        let context = self.redis_completion_context();
        for tab in &self.tabs {
            tab.editor.update(cx, |e, cx| {
                e.set_redis_completion(context.clone(), cx);
            });
        }
    }

    /// Connect-time (and database-switch) path for a Redis profile: push
    /// what is known now, then ask the server for its own command docs
    /// once per profile per session. A refusal (ACL, or a server older
    /// than 7.0) leaves the bundled vocabulary in place.
    pub(super) fn connect_redis_intellisense(
        &mut self,
        profile: ConnectionProfile,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        // Whatever SQL catalog the previous connection left live describes
        // another server; clear it, and let the push stamp the engine on
        // every editor so they switch to command completion.
        self.completion_catalog = Arc::new(super::completion_cache::merge_user_snippets(
            sqlly_intel::intellisense::CompletionCatalog::default(),
            &self.snippet_prefs,
        ));
        self.completion_procedures = Arc::new(Vec::new());
        self.completion_snapshot = Arc::new(sqlly_lang::sqlmodel::ModelSnapshot::empty());
        self.push_completion_state_to_editors(cx);
        self.push_redis_completion_to_editors(cx);
        let profile_id = profile.id.0;
        self.redis_intellisense.ensure_values(profile_id);
        // The query-bar refresh button asks the server again in full: the
        // vocabulary (unless a fetch is already running) and every
        // server-provided list and remembered failure are dropped first.
        if force {
            self.redis_intellisense.forget_vocabulary(profile_id);
            if let Some(catalog) = self.redis_intellisense.values_for(profile_id) {
                catalog.clear();
            }
        }
        // Server-wide lists are asked for once per connection; a database
        // switch keeps them (keys follow the database on their own).
        if self
            .redis_intellisense
            .begin_server_lists(profile_id, force)
        {
            self.load_redis_value_sets(&profile, cx);
        }
        self.push_redis_completion_to_editors(cx);
        self.load_falkordb_graphs(&profile, cx);
        if self.redis_intellisense.has_vocabulary(profile_id)
            || !self.redis_intellisense.begin_fetch(profile_id)
        {
            return;
        }
        let services = self.services_for_profile(&profile);
        let context = ToolDialogContext::new(profile, services);
        crate::tool_dialog::run_query_with_cap(
            &context,
            "SQLLY.COMMANDS".to_string(),
            COMMANDS_ROW_CAP,
            cx,
            move |this, outcome, cx| {
                this.redis_intellisense.end_fetch(profile_id);
                match vocabulary_from_outcome(&outcome) {
                    Some(vocabulary) => {
                        this.log.log_verbose(
                            "intellisense",
                            &format!(
                                "Redis command vocabulary from the server: {} commands",
                                vocabulary.len()
                            ),
                        );
                        this.redis_intellisense
                            .set_vocabulary(profile_id, vocabulary);
                        if this.active_profile.as_ref().map(|p| p.id.0) == Some(profile_id) {
                            this.push_redis_completion_to_editors(cx);
                        }
                    }
                    None => {
                        this.redis_intellisense.refuse_vocabulary(profile_id);
                        this.log.log_verbose(
                            "intellisense",
                            &format!(
                                "Redis command docs unavailable, keeping the bundled vocabulary: {}",
                                outcome
                                    .error
                                    .as_deref()
                                    .unwrap_or("empty COMMAND DOCS reply")
                            ),
                        );
                    }
                }
            },
        );
    }

    /// A lookup an editor's catalog queued (the keys behind a typed
    /// prefix, a stream's groups, a stale server-wide list): run its
    /// read-only command on the profile that owns the catalog and file the
    /// reply there. A lookup for a connection or database that is no
    /// longer the active one is dropped (the editor asks again when it
    /// needs it); a failed one is not asked again for a while.
    pub(super) fn run_redis_value_request(
        &mut self,
        request: ValueRequest,
        catalog: Arc<ValueCatalog>,
        cx: &mut Context<Self>,
    ) {
        let owner = self.redis_intellisense.profile_of_catalog(&catalog);
        let Some(profile) = self
            .active_profile
            .clone()
            .filter(|p| p.database_type.is_command_engine() && Some(p.id.0) == owner)
        else {
            catalog.request_finished(&request);
            return;
        };
        let database = profile.database.clone().unwrap_or_else(|| "0".to_string());
        if request_database(&request).is_some_and(|asked| asked != database) {
            catalog.request_finished(&request);
            return;
        }
        if let ValueRequest::Detail(detail) = &request {
            self.run_redis_detail_request(detail.clone(), profile, catalog, cx);
            return;
        }
        let Some((sql, cap)) = value_request_command(&request) else {
            catalog.request_finished(&request);
            return;
        };
        let services = self.services_for_profile(&profile);
        let context = ToolDialogContext::new(profile, services);
        crate::tool_dialog::run_query_with_cap(&context, sql, cap, cx, move |this, outcome, cx| {
            if file_value_answer(&catalog, &request, &database, &outcome) {
                catalog.request_finished(&request);
            } else {
                this.log.log_verbose(
                    "intellisense",
                    &format!(
                        "Redis lookup {request:?} failed, not retried for {} s: {}",
                        sqlly_intel::redis_complete::RETRY_FAILED_AFTER.as_secs(),
                        outcome.error.as_deref().unwrap_or("no answer")
                    ),
                );
                catalog.request_failed(&request);
            }
            this.refresh_redis_popups(cx);
        });
    }

    /// A lookup answered: update an open completion popup in place, and
    /// an open Command Helper (ACL rules may have just arrived).
    pub(super) fn refresh_redis_popups(&mut self, cx: &mut Context<Self>) {
        let context = self.redis_completion_context();
        for tab in &self.tabs {
            tab.editor.update(cx, |editor, cx| {
                editor.refresh_redis_completion(&context, cx);
            });
        }
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(helper) = &self.overlays.redis_command_helper {
            helper.update(cx, |_, cx| cx.notify());
        }
    }

    /// Forget the key lists of the active Redis profile: a run on its
    /// editor may have written or removed keys.
    pub(super) fn forget_redis_scanned_keys(&mut self) {
        let Some(profile) = self
            .active_profile
            .as_ref()
            .filter(|p| p.database_type.is_command_engine())
        else {
            return;
        };
        if let Some(catalog) = self.redis_intellisense.values_for(profile.id.0) {
            catalog.invalidate_keys(&profile.database.clone().unwrap_or_else(|| "0".into()));
        }
    }

    /// The server-wide lists: one read-only command each, answered into
    /// the profile's catalog. A refusal leaves that list empty and is
    /// not retried on this connection.
    fn load_redis_value_sets(&mut self, profile: &ConnectionProfile, cx: &mut Context<Self>) {
        let Some(catalog) = self.redis_intellisense.values_for(profile.id.0) else {
            return;
        };
        let cluster = is_pinned_cluster(profile);
        if !self.redis_intellisense.acl_refused.contains(&profile.id.0) {
            let profile_id = profile.id.0;
            let services = self.services_for_profile(profile);
            let context = ToolDialogContext::new(profile.clone(), services);
            let catalog = catalog.clone();
            crate::tool_dialog::run_query_with_cap(
                &context,
                "ACL WHOAMI\nACL LIST".to_string(),
                4_000,
                cx,
                move |this, outcome, cx| {
                    match acl_rules_from_outcome(&outcome) {
                        Some(rules) => catalog.set_acl_rules(rules),
                        None => catalog.clear_acl_rules(),
                    }
                    // A NOPERM (or a server without ACLs) answers the same
                    // way next time: remember it instead of asking on
                    // every connect.
                    if outcome.error.is_some() {
                        this.redis_intellisense.acl_refused.insert(profile_id);
                    }
                    this.log.log_verbose(
                        "intellisense",
                        &format!(
                            "Redis ACL rules: {}",
                            outcome.error.as_deref().unwrap_or("loaded")
                        ),
                    );
                    this.refresh_redis_popups(cx);
                },
            );
        }
        {
            let profile_id = profile.id.0;
            let services = self.services_for_profile(profile);
            let context = ToolDialogContext::new(profile.clone(), services);
            crate::tool_dialog::run_query_with_cap(
                &context,
                "SQLLY.SERVERINFO".to_string(),
                8,
                cx,
                move |this, outcome, cx| {
                    this.redis_intellisense
                        .set_server_version(profile_id, server_version_from_outcome(&outcome));
                    this.log.log_verbose(
                        "intellisense",
                        &format!(
                            "Redis server version: {}",
                            outcome.error.as_deref().unwrap_or("loaded")
                        ),
                    );
                    this.refresh_redis_popups(cx);
                },
            );
        }
        for (what, set, sql, column) in VALUE_SETS {
            if *set == ValueSet::ClusterNode && !cluster {
                catalog.mark_denied(*set);
                continue;
            }
            let services = self.services_for_profile(profile);
            let context = ToolDialogContext::new(profile.clone(), services);
            let catalog = catalog.clone();
            crate::tool_dialog::run_query_with_cap(
                &context,
                sql.to_string(),
                4_000,
                cx,
                move |this, outcome, cx| {
                    match strings_from_outcome(&outcome, column) {
                        Some(names) => catalog.replace(*set, names),
                        None => catalog.mark_denied(*set),
                    }
                    this.log.log_verbose(
                        "intellisense",
                        &format!(
                            "Redis {what}: {}",
                            outcome.error.as_deref().unwrap_or("loaded")
                        ),
                    );
                    this.refresh_redis_popups(cx);
                },
            );
        }
    }

    /// FalkorDB: sample the graphs of the profile's database once per
    /// connect so `GRAPH.QUERY` lines complete labels, types and
    /// properties. A server without the module answers `GRAPH.LIST` with an
    /// error and the list stays empty.
    pub(super) fn load_falkordb_graphs(
        &mut self,
        profile: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        let profile_id = profile.id.0;
        if !self.redis_intellisense.graphs_in_flight.insert(profile_id) {
            return;
        }
        let services = self.services_for_profile(profile);
        let profile = profile.clone();
        let task = cx.background_spawn(crate::graph::falkordb::load_graphs_on_background(
            services, profile,
        ));
        cx.spawn(async move |this, cx| {
            let graphs = task.await;
            this.update(cx, |this, cx| {
                this.redis_intellisense.graphs_in_flight.remove(&profile_id);
                if graphs.is_empty() {
                    return;
                }
                this.log.log_verbose(
                    "intellisense",
                    &format!("FalkorDB graphs sampled for completion: {}", graphs.len()),
                );
                this.redis_intellisense.set_graphs(profile_id, graphs);
                if this.active_profile.as_ref().map(|p| p.id.0) == Some(profile_id) {
                    this.push_redis_completion_to_editors(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// The explorer finished a key scan: remember the names for key-slot
    /// completion and refresh the editors when the scan was on the active
    /// profile.
    pub(super) fn merge_redis_keys_from_scan(
        &mut self,
        profile_id: uuid::Uuid,
        database: &str,
        keys: Vec<KnownKey>,
        cx: &mut Context<Self>,
    ) {
        self.redis_intellisense
            .merge_keys(profile_id, database, keys);
        if self.active_profile.as_ref().map(|p| p.id.0) == Some(profile_id) {
            self.push_redis_completion_to_editors(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_dialog::ToolQuerySet;

    fn profile(id: uuid::Uuid, database: Option<&str>) -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "r",
            "localhost",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        p.id = sqlly_core::ConnectionId(id);
        p.database_type = sqlly_core::DatabaseType::Redis;
        p.database = database.map(str::to_string);
        p
    }

    #[test]
    fn context_falls_back_to_the_bundle_and_tracks_keys_per_profile_and_database() {
        let mut state = RedisIntelliSenseState::default();
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        let ctx = state.context_for(&profile(a, Some("3")));
        assert!(ctx.vocabulary.get("HSET").is_some());
        assert_eq!(ctx.database, "3");
        assert!(ctx.keys.is_empty());
        state.merge_keys(
            a,
            "3",
            vec![KnownKey {
                name: "user:1".into(),
                kind: "hash".into(),
            }],
        );
        assert_eq!(state.context_for(&profile(a, Some("3"))).keys.len("3"), 1);
        assert_eq!(state.context_for(&profile(b, Some("3"))).keys.len("3"), 0);
        assert_eq!(state.context_for(&profile(a, None)).database, "0");
    }

    fn outcome(columns: &[&str], rows: &[Vec<CellValue>]) -> ToolQueryOutcome {
        ToolQueryOutcome {
            sets: vec![ToolQuerySet {
                columns: columns
                    .iter()
                    .map(|name| sqlly_core::ResultColumn {
                        name: (*name).to_string(),
                        data_type: "string".to_string(),
                        nullable: false,
                    })
                    .collect(),
                rows: rows.to_vec(),
            }],
            error: None,
        }
    }

    #[test]
    fn value_lookups_read_the_named_column_and_refusals_stay_empty() {
        let outcome = outcome(
            &["key", "type", "ttl_seconds"],
            &[
                vec![
                    CellValue::String("user:1".into()),
                    CellValue::String("hash".into()),
                    CellValue::I64(-1),
                ],
                vec![
                    CellValue::String("user:2".into()),
                    CellValue::Null,
                    CellValue::I64(60),
                ],
            ],
        );
        assert_eq!(
            keys_from_outcome(&outcome),
            Some(vec![
                KnownKey {
                    name: "user:1".into(),
                    kind: "hash".into()
                },
                KnownKey {
                    name: "user:2".into(),
                    kind: "unknown".to_string()
                },
            ])
        );
        assert_eq!(
            strings_from_outcome(&outcome, "type"),
            Some(vec!["hash".to_string()])
        );
        // The first column when no name is given.
        assert_eq!(
            strings_from_outcome(&outcome, ""),
            Some(vec!["user:1".to_string(), "user:2".to_string()])
        );
        let mut refused = outcome.clone();
        refused.error = Some("NOPERM".into());
        assert_eq!(strings_from_outcome(&refused, "key"), None);
        assert_eq!(keys_from_outcome(&refused), None);
        assert_eq!(
            strings_from_outcome(&ToolQueryOutcome::default(), "key"),
            None
        );
    }

    #[test]
    fn acl_rules_come_from_the_whoami_and_list_sets() {
        let mut sets = outcome(&["value"], &[vec![CellValue::String("APP".into())]]).sets;
        let mut list = outcome(&["index", "value"], &[]).sets;
        list[0].rows = vec![
            vec![
                CellValue::I64(0),
                CellValue::String("user default on ~* +@all".into()),
            ],
            vec![
                CellValue::I64(1),
                CellValue::String("user APP on ~* +@read -@dangerous".into()),
            ],
        ];
        sets.append(&mut list);
        let rules =
            acl_rules_from_outcome(&ToolQueryOutcome { sets, error: None }).expect("rules parsed");
        assert!(!rules.allows(bundled().get("FLUSHALL").expect("known")));
        assert!(rules.allows(bundled().get("GET").expect("known")));

        let refused = ToolQueryOutcome {
            sets: vec![],
            error: Some("NOPERM".into()),
        };
        assert!(acl_rules_from_outcome(&refused).is_none());
    }

    #[test]
    fn the_status_bar_only_speaks_once_the_server_answered_or_refused() {
        let mut state = RedisIntelliSenseState::default();
        let id = uuid::Uuid::new_v4();
        assert_eq!(state.command_source(id), None);
        state.refuse_vocabulary(id);
        assert_eq!(
            state.command_source(id),
            Some(crate::status_bar::RedisCommandsChip::Bundled { version: None })
        );
        let rows = [(
            "get",
            "{\"summary\":\"read\"}",
            "[\"get\",2,\"readonly\",[],0,0,0,[]]",
        )];
        state.set_vocabulary(
            id,
            CommandVocabulary::from_server_rows(rows).expect("parsed"),
        );
        assert_eq!(
            state.command_source(id),
            Some(crate::status_bar::RedisCommandsChip::Server {
                command_count: 1,
                version: None
            })
        );
        state.set_server_version(id, Some("Redis 7.4.7".to_string()));
        assert_eq!(
            state.command_source(id),
            Some(crate::status_bar::RedisCommandsChip::Server {
                command_count: 1,
                version: Some("Redis 7.4.7".to_string())
            })
        );
        // A refresh forgets the answer so the server is asked again.
        assert!(state.forget_vocabulary(id));
        assert_eq!(state.command_source(id), None);
    }

    #[test]
    fn each_profile_gets_its_own_value_catalog() {
        let mut state = RedisIntelliSenseState::default();
        let a = uuid::Uuid::new_v4();
        let b = uuid::Uuid::new_v4();
        assert!(state.values_for(a).is_none());
        state.ensure_values(a);
        let catalog = state.values_for(a).unwrap();
        catalog.replace(ValueSet::AclUser, vec!["app".into()]);
        state.ensure_values(a);
        assert!(Arc::ptr_eq(&state.values_for(a).unwrap(), &catalog));
        assert!(
            state
                .context_for(&profile(b, None))
                .values
                .matching(ValueSet::AclUser, "0", None, "", 10)
                .is_none()
        );
    }

    #[test]
    fn server_wide_lists_load_once_per_connection_unless_refreshed() {
        let mut state = RedisIntelliSenseState::default();
        let id = uuid::Uuid::new_v4();
        assert!(state.begin_server_lists(id, false), "first connect");
        assert!(
            !state.begin_server_lists(id, false),
            "a database switch (or a second connect while loading) does not ask again"
        );
        state.acl_refused.insert(id);
        assert!(
            state.begin_server_lists(id, true),
            "the refresh button asks again"
        );
        assert!(
            !state.acl_refused.contains(&id),
            "and retries a refused ACL LIST"
        );
        state.disconnected(id);
        assert!(
            state.begin_server_lists(id, false),
            "a reconnect asks again"
        );
    }

    #[test]
    fn a_disconnect_clears_in_flight_markers_and_a_delete_prunes_the_profile() {
        let mut state = RedisIntelliSenseState::default();
        let id = uuid::Uuid::new_v4();
        let other = uuid::Uuid::new_v4();
        state.ensure_values(id);
        state.ensure_values(other);
        let catalog = state.values_for(id).unwrap();
        let request = ValueRequest::Keys {
            database: "0".into(),
            prefix: "us".into(),
        };
        catalog.need(request.clone());
        assert!(state.begin_fetch(id));
        state.graphs_in_flight.insert(id);
        state.disconnected(id);
        assert!(!catalog.is_pending(&request));
        assert!(catalog.take_queued().is_none());
        assert!(state.begin_fetch(id), "the vocabulary fetch may run again");
        assert!(state.graphs_in_flight.is_empty());

        state.merge_keys(id, "0", vec![]);
        state.set_server_version(id, Some("Redis 8".into()));
        state.set_graphs(id, Vec::new());
        state.refuse_vocabulary(id);
        assert_eq!(state.profile_of_catalog(&catalog), Some(id));
        state.forget_profile(id);
        assert!(state.values_for(id).is_none());
        assert_eq!(state.profile_of_catalog(&catalog), None);
        assert!(!state.keys.contains_key(&id));
        assert!(!state.server_versions.contains_key(&id));
        assert!(!state.graphs.contains_key(&id));
        assert!(!state.refused.contains(&id));
        assert!(!state.in_flight.contains(&id));
        assert!(state.values_for(other).is_some(), "other profiles are kept");
    }

    #[test]
    fn lookup_answers_are_filed_and_failures_reported() {
        let catalog = ValueCatalog::default();
        let groups = ValueRequest::StreamGroups {
            database: "2".into(),
            key: "events".into(),
        };
        assert_eq!(request_database(&groups), Some("2"));
        assert_eq!(
            value_request_command(&groups).map(|(sql, _)| sql),
            Some("SQLLY.XGROUPS events".to_string())
        );
        let answer = outcome(&["group"], &[vec![CellValue::String("g1".into())]]);
        assert!(file_value_answer(&catalog, &groups, "2", &answer));
        assert!(
            catalog
                .matching(ValueSet::StreamGroup, "2", Some(("events", None)), "", 10)
                .is_some()
        );
        let refused = ToolQueryOutcome {
            sets: Vec::new(),
            error: Some("NOPERM this user has no permissions to run the 'xinfo' command".into()),
        };
        assert!(!file_value_answer(&catalog, &groups, "2", &refused));

        // A stale server-wide list is refreshed with its connect-time lookup.
        let channels = ValueRequest::Global(ValueSet::Channel);
        assert_eq!(request_database(&channels), None);
        assert_eq!(
            value_request_command(&channels),
            Some(("PUBSUB CHANNELS".to_string(), 4_000))
        );
        let answer = outcome(&["value"], &[vec![CellValue::String("news".into())]]);
        assert!(file_value_answer(&catalog, &channels, "0", &answer));
        assert_eq!(
            &*catalog
                .matching(ValueSet::Channel, "0", None, "", 10)
                .unwrap(),
            &["news".to_string()]
        );
    }

    #[test]
    fn server_rows_become_the_profiles_vocabulary_and_errors_keep_the_bundle() {
        let row = |name: &str, docs: &str, info: &str| {
            vec![
                CellValue::String(name.into()),
                CellValue::String(docs.into()),
                CellValue::String(info.into()),
            ]
        };
        let outcome = ToolQueryOutcome {
            sets: vec![ToolQuerySet {
                columns: Vec::new(),
                rows: vec![
                    row(
                        "GET",
                        r#"{"summary":"Returns a value.","group":"string","arguments":[{"name":"key","type":"key"}]}"#,
                        r#"["get",2,["readonly"],1,1,1,["@read"],[],[],[]]"#,
                    ),
                    row(
                        "MYMODULE.DO",
                        "{}",
                        r#"["mymodule.do",-1,["write","module"],0,0,0,[],[],[],[]]"#,
                    ),
                ],
            }],
            error: None,
        };
        let vocabulary = vocabulary_from_outcome(&outcome).expect("parsed");
        assert!(vocabulary.get("GET").is_some());
        assert!(
            vocabulary.get("MYMODULE.DO").is_some(),
            "server-only commands complete"
        );
        assert!(vocabulary.get("HSET").is_none());
        assert!(vocabulary.get("SQLLY.KEYS").is_some());
        let mut state = RedisIntelliSenseState::default();
        let id = uuid::Uuid::new_v4();
        state.set_vocabulary(id, vocabulary);
        assert!(state.has_vocabulary(id));
        assert!(
            state
                .context_for(&profile(id, None))
                .vocabulary
                .get("MYMODULE.DO")
                .is_some()
        );
        let refused = ToolQueryOutcome {
            sets: Vec::new(),
            error: Some("NOPERM this user has no permissions to run the 'command' command".into()),
        };
        assert!(vocabulary_from_outcome(&refused).is_none());
        assert!(vocabulary_from_outcome(&ToolQueryOutcome::default()).is_none());
    }

    #[test]
    fn key_completion_treats_the_typed_prefix_as_literal_text() {
        assert_eq!(key_completion_command("user:"), "SQLLY.KEYS user:* 100");
        assert_eq!(
            key_completion_command("cache[1"),
            "SQLLY.KEYS \"cache\\\\[1*\" 100"
        );
        // The pattern the server receives matches only the literal prefix.
        let pattern = crate::schema_tree::redis::prefix_pattern("a*b?");
        assert_eq!(pattern, "a\\*b\\?*");
    }
}

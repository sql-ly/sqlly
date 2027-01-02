use sqlly_core::{ConnectionProfile, ObjectKind};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType, DbFeature};
use sqlly_services::{ForeignKeyRow, ProcedureParameter, Services};
use uuid::Uuid;

use super::model::{ConstraintKind, NodeKind, TreeNode, find_node_any};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadState {
    Unloaded,
    Loading,
    Loaded,
    /// The load genuinely failed — a dropped connection, a timeout, a malformed
    /// response. Something is wrong and the user may want to retry.
    Failed(String),
    /// The server understood the request and refused it for lack of permission.
    ///
    /// Distinct from [`LoadState::Failed`] on purpose: "the SELECT permission
    /// was denied on msdb" is not a malfunction, it is the normal and correct
    /// condition of a locked-down production box. Painting it in red error text
    /// next to real failures is how error blindness starts — the user learns
    /// that red in this tree means nothing, and then misses the red that
    /// mattered.
    PermissionDenied(String),
}

/// Sort a load error into [`LoadState::PermissionDenied`] or
/// [`LoadState::Failed`] by what SQL Server actually said.
///
/// Matching on message text is unlovely, but the engine surfaces these as plain
/// strings by the time they reach the tree, and the distinction is worth more to
/// the user than the purity is to us.
pub(crate) fn classify_load_error(error: String) -> LoadState {
    let lower = error.to_lowercase();
    // Msg 229 (permission denied on object), Msg 262 (permission denied in
    // database), Msg 916 (principal cannot access the database under the
    // current security context), Msg 4060 (cannot open database).
    let denied = [
        "permission was denied",
        "permission denied",
        "is not able to access the database",
        "cannot open database",
        "not enough privileges",
        "access_denied",
    ]
    .iter()
    .any(|needle| lower.contains(needle));

    if denied {
        LoadState::PermissionDenied(error)
    } else {
        LoadState::Failed(error)
    }
}
/// Databases SQL Server ships with, matched for the system-database placement
/// preference on any engine (harmless on those that have no such database).
const SYSTEM_DATABASES: [&str; 4] = ["master", "tempdb", "model", "msdb"];

/// The databases a fresh PostgreSQL cluster is born with: the two template
/// databases and the `postgres` maintenance database that `initdb` creates.
/// The direct analog of SQL Server's shipped [`SYSTEM_DATABASES`].
const PG_SYSTEM_DATABASES: [&str; 3] = ["template0", "template1", "postgres"];

/// Databases ClickHouse ships with for catalog introspection and SQL standard
/// metadata views.
const CH_SYSTEM_DATABASES: [&str; 2] = ["system", "information_schema"];

/// Schemas SQL Server ships with, for the system-schema placement preference.
/// `db_*` role schemas are matched by prefix in [`is_system_schema`].
const SYSTEM_SCHEMAS: [&str; 3] = ["sys", "INFORMATION_SCHEMA", "guest"];

/// Whether `name` is a database the engine ships with, for the System Databases
/// placement preference. The SQL Server names are matched on every engine (they
/// don't collide with real user databases elsewhere); PostgreSQL adds its
/// template + maintenance databases.
pub(crate) fn is_system_database(name: &str, db_type: DatabaseType) -> bool {
    if SYSTEM_DATABASES
        .iter()
        .any(|s| s.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if db_type.connection_kind() == ConnectionKind::PostgresWire {
        return PG_SYSTEM_DATABASES
            .iter()
            .any(|s| s.eq_ignore_ascii_case(name));
    }
    if db_type.connection_kind() == ConnectionKind::ClickHouseHttp {
        return CH_SYSTEM_DATABASES
            .iter()
            .any(|s| s.eq_ignore_ascii_case(name));
    }
    false
}

/// Whether `name` is a schema the engine ships with, for the System Schemas
/// placement preference. SQL Server: `sys` / `INFORMATION_SCHEMA` / `guest` and
/// the `db_*` fixed-role schemas. PostgreSQL: `information_schema` (matched by
/// the shared list) plus every `pg_`-prefixed internal schema (`pg_catalog`,
/// `pg_toast`, `pg_temp_*`) and CockroachDB's `crdb_internal`.
pub(crate) fn is_system_schema(name: &str, db_type: DatabaseType) -> bool {
    if SYSTEM_SCHEMAS.iter().any(|s| s.eq_ignore_ascii_case(name))
        || name.to_ascii_lowercase().starts_with("db_")
    {
        return true;
    }
    if db_type.connection_kind() == ConnectionKind::PostgresWire {
        let lower = name.to_ascii_lowercase();
        return lower.starts_with("pg_") || lower == "crdb_internal";
    }
    false
}

/// The Tables/Views/Programmability folder trio under a database (or under a
/// schema folder when the schema-folders display mode is active).
pub(crate) fn object_type_folders(node_id: &str, child_depth: usize) -> Vec<TreeNode> {
    vec![
        TreeNode::new(
            format!("{node_id}:tables"),
            crate::localization::text("explorer.schema_tree.tables_folder"),
            NodeKind::TablesFolder,
            child_depth,
        ),
        TreeNode::new(
            format!("{node_id}:views"),
            crate::localization::text("explorer.schema_tree.views_folder"),
            NodeKind::ViewsFolder,
            child_depth,
        ),
        TreeNode::new(
            format!("{node_id}:prog"),
            crate::localization::text("explorer.schema_tree.programmability_folder"),
            NodeKind::ProgrammabilityFolder,
            child_depth,
        ),
    ]
}

/// Engine-specific folders at the database (or schema) level beyond the
/// Tables/Views/Programmability trio.
pub(crate) fn database_extra_folders(
    node_id: &str,
    child_depth: usize,
    db: DatabaseType,
) -> Vec<TreeNode> {
    let mut folders = Vec::new();
    if db.supports_feature(DbFeature::MaterializedViews) && db != DatabaseType::CockroachDb {
        folders.push(TreeNode::new(
            format!("{node_id}:matviews"),
            crate::localization::text("explorer.schema_tree.materialized_views_folder"),
            NodeKind::MaterializedViewsFolder,
            child_depth,
        ));
    }
    if db.supports_feature(DbFeature::Sequences) {
        folders.push(TreeNode::new(
            format!("{node_id}:sequences"),
            crate::localization::text("explorer.schema_tree.sequences_folder"),
            NodeKind::SequencesFolder,
            child_depth,
        ));
    }
    if matches!(
        db,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase | DatabaseType::Oracle
    ) {
        folders.push(TreeNode::new(
            format!("{node_id}:externaltables"),
            crate::localization::text("explorer.schema_tree.external_tables_folder"),
            NodeKind::ExternalTablesFolder,
            child_depth,
        ));
        folders.push(TreeNode::new(
            format!("{node_id}:synonyms"),
            crate::localization::text("explorer.schema_tree.synonyms_folder"),
            NodeKind::SynonymsFolder,
            child_depth,
        ));
    }
    if db.connection_kind() == ConnectionKind::PostgresWire && db != DatabaseType::CockroachDb {
        folders.push(TreeNode::new(
            format!("{node_id}:extensions"),
            crate::localization::text("explorer.schema_tree.extensions_folder"),
            NodeKind::ExtensionsFolder,
            child_depth,
        ));
    }
    // Packages: Oracle, and MariaDB (CREATE PACKAGE: 11.4+, or any version
    // in Oracle mode); MySQL has none.
    if matches!(db, DatabaseType::MariaDb | DatabaseType::Oracle) {
        folders.push(TreeNode::new(
            format!("{node_id}:packages"),
            crate::localization::text("explorer.schema_tree.packages_folder"),
            NodeKind::PackagesFolder,
            child_depth,
        ));
    }
    if matches!(db, DatabaseType::MySql | DatabaseType::MariaDb) {
        folders.push(TreeNode::new(
            format!("{node_id}:events"),
            crate::localization::text("explorer.schema_tree.events_folder"),
            NodeKind::EventsFolder,
            child_depth,
        ));
    }
    // Oracle's counterpart of an event is a DBMS_SCHEDULER job.
    if db == DatabaseType::Oracle {
        let mut jobs = TreeNode::new(
            format!("{node_id}:events"),
            String::new(),
            NodeKind::EventsFolder,
            child_depth,
        );
        jobs.set_localized_title(|| {
            crate::localization::text("explorer.schema_tree.scheduler_jobs_folder")
        });
        folders.push(jobs);
    }
    if db.supports_feature(DbFeature::Triggers) {
        folders.push(TreeNode::new(
            format!("{node_id}:dbtriggers"),
            crate::localization::text("explorer.schema_tree.database_triggers_folder"),
            NodeKind::DatabaseTriggersFolder,
            child_depth,
        ));
    }
    folders
}

/// How a database's objects are grouped. A semantic model has no schemas, so
/// its tables are listed directly whatever the preference says.
fn schema_display(
    prefs: &crate::preferences::DataModelPreferences,
    db: DatabaseType,
) -> crate::preferences::SchemaDisplayMode {
    if db.is_dax() {
        crate::preferences::SchemaDisplayMode::FlatPrefixed
    } else {
        prefs.schema_display
    }
}

fn object_folders_for_db(node_id: &str, child_depth: usize, db: DatabaseType) -> Vec<TreeNode> {
    if db.is_dax() {
        // Tables hold everything a model has: its columns and measures.
        let mut folders = object_type_folders(node_id, child_depth);
        folders.retain(|node| matches!(node.kind, NodeKind::TablesFolder));
        return folders;
    }
    if db.is_lance() {
        let mut folders: Vec<_> = object_type_folders(node_id, child_depth)
            .into_iter()
            .filter(|node| matches!(node.kind, NodeKind::TablesFolder))
            .collect();
        for node in &mut folders {
            node.set_localized_title(|| crate::localization::text("lance.explorer.tables_folder"));
        }
        return folders;
    }
    if db.is_kql() {
        return super::kusto::object_folders(node_id, child_depth);
    }
    let mut folders = object_type_folders(node_id, child_depth);
    folders.extend(database_extra_folders(node_id, child_depth, db));
    folders
}

/// A per-(connection, database) cache of the database-wide foreign-key listing.
/// Expanding a table's Foreign Keys folder issues a whole-database FK query;
/// without this, expanding N tables meant N identical full-DB queries. Cloned
/// into each lazy-load task (cheap `Rc`), and cleared on any tree refresh /
/// connection change so a schema edit is never served from a stale listing.
/// (connection id, database) → the database's foreign-key listing.
pub(crate) type FkCacheMap =
    std::collections::HashMap<(Uuid, String), std::rc::Rc<Vec<ForeignKeyRow>>>;

#[derive(Clone, Default)]
pub(crate) struct ForeignKeyCache {
    inner: std::rc::Rc<std::cell::RefCell<FkCacheMap>>,
}

impl ForeignKeyCache {
    pub(crate) async fn foreign_keys(
        &self,
        services: &Services,
        profile: &ConnectionProfile,
        database: &str,
    ) -> sqlly_core::StudioResult<std::rc::Rc<Vec<ForeignKeyRow>>> {
        let key = (profile.id.0, database.to_string());
        // Borrow only to read/clone the Rc; never hold it across the await.
        if let Some(hit) = self.inner.borrow().get(&key).cloned() {
            return Ok(hit);
        }
        let rows = std::rc::Rc::new(
            services
                .metadata
                .list_foreign_keys(profile, database)
                .await?,
        );
        self.inner
            .borrow_mut()
            .insert(key, std::rc::Rc::clone(&rows));
        Ok(rows)
    }

    pub(crate) fn clear(&self) {
        self.inner.borrow_mut().clear();
    }
}

/// The schema a node *is* or belongs to as a database-level listing entry
/// (a schema folder, or a table/view/routine/… row in an object folder).
/// `None` for folders, columns and every other kind that is not itself a
/// schema-owned object.
fn listed_schema(kind: &NodeKind) -> Option<&str> {
    match kind {
        NodeKind::SchemaFolder { schema }
        | NodeKind::Table { schema, .. }
        | NodeKind::View { schema, .. }
        | NodeKind::Procedure { schema, .. }
        | NodeKind::Function { schema, .. }
        | NodeKind::MaterializedView { schema, .. }
        | NodeKind::Type { schema, .. }
        | NodeKind::Sequence { schema, .. }
        | NodeKind::Synonym { schema, .. }
        | NodeKind::Event { schema, .. }
        | NodeKind::Package { schema, .. }
        | NodeKind::ExternalTable { schema, .. }
        | NodeKind::Trigger { schema, .. } => Some(schema),
        _ => None,
    }
}

/// Folders whose children are schemas or schema-owned objects, so pruning
/// descends into them (preloaded grouping folders and hydrated object
/// folders).
fn lists_schema_entries(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::SystemSchemasFolder
            | NodeKind::EmptySchemasFolder
            | NodeKind::TablesFolder
            | NodeKind::ViewsFolder
            | NodeKind::ProgrammabilityFolder
            | NodeKind::TypesFolder
            | NodeKind::MaterializedViewsFolder
            | NodeKind::SequencesFolder
            | NodeKind::SynonymsFolder
            | NodeKind::EventsFolder
            | NodeKind::PackagesFolder
            | NodeKind::ExternalTablesFolder
            | NodeKind::KustoFolder { .. }
            | NodeKind::DatabaseTriggersFolder
    )
}

/// Remove the schemas a connection hides from the explorer: their schema
/// folders (wherever the placement rules put them) and, in the flat
/// `schema.name` mode, their objects in the object folders. A System or
/// Empty Schemas folder left with nothing in it is dropped too. Only the
/// tree is affected; nothing else reads this.
pub(crate) fn prune_hidden_schemas(
    nodes: &mut Vec<TreeNode>,
    hidden: &std::collections::BTreeSet<String>,
) {
    if hidden.is_empty() {
        return;
    }
    nodes.retain_mut(|node| {
        if listed_schema(&node.kind).is_some_and(|schema| hidden.contains(schema)) {
            return false;
        }
        if lists_schema_entries(&node.kind) {
            prune_hidden_schemas(&mut node.children, hidden);
            if matches!(
                node.kind,
                NodeKind::SystemSchemasFolder | NodeKind::EmptySchemasFolder
            ) && node.children.is_empty()
            {
                return false;
            }
        }
        true
    })
}

/// Whether a load of `kind` lists schemas or schema-owned objects that the
/// connection's hidden schemas apply to.
fn level_lists_schemas(kind: &NodeKind) -> bool {
    matches!(kind, NodeKind::Database(_)) || lists_schema_entries(kind)
}

fn lance_metadata_state_node(
    parent_id: &str,
    depth: usize,
    key: &'static str,
    detail: Option<String>,
) -> TreeNode {
    let mut node = TreeNode::new(
        format!("{parent_id}:state:{key}"),
        "",
        NodeKind::Error,
        depth,
    );
    node.set_localized_title(move || crate::localization::text(key));
    node.detail = detail;
    node.load_state = LoadState::Loaded;
    node
}

/// Versions listed directly under a Lance table's Versions folder, newest
/// first; older ones fold into one "N older versions" folder.
const RECENT_VERSIONS: usize = 5;
/// The folded folder's id suffix. It is itself a Versions folder, so its
/// version rows keep resolving their table, and a refresh of it reloads only
/// the older versions.
const OLDER_VERSIONS_SUFFIX: &str = ":older";

fn version_nodes(
    node_id: &str,
    depth: usize,
    mut versions: Vec<sqlly_services::metadata::DatasetVersionNode>,
    schema: &str,
    table: &str,
) -> Vec<TreeNode> {
    versions.sort_by_key(|version| std::cmp::Reverse(version.version));
    let newest_day = versions
        .first()
        .map(|version| version.timestamp.date_naive());
    if node_id.ends_with(OLDER_VERSIONS_SUFFIX) {
        return versions
            .into_iter()
            .skip(RECENT_VERSIONS)
            .map(|version| dataset_version_node(node_id, depth, version, newest_day))
            .collect();
    }
    // Folding a single version would only add a click.
    if versions.len() <= RECENT_VERSIONS + 1 {
        return versions
            .into_iter()
            .map(|version| dataset_version_node(node_id, depth, version, newest_day))
            .collect();
    }
    let older = versions.split_off(RECENT_VERSIONS);
    let mut nodes: Vec<TreeNode> = versions
        .into_iter()
        .map(|version| dataset_version_node(node_id, depth, version, newest_day))
        .collect();
    let folder_id = format!("{node_id}{OLDER_VERSIONS_SUFFIX}");
    let count = older.len().to_string();
    let mut folder = TreeNode::new(
        folder_id.clone(),
        "",
        NodeKind::VersionsFolder {
            schema: schema.to_string(),
            table: table.to_string(),
        },
        depth,
    );
    folder.set_localized_title(move || {
        crate::localization::format("lance.explorer.older_versions", &[("count", &count)])
    });
    folder.children = older
        .into_iter()
        .map(|version| dataset_version_node(&folder_id, depth + 1, version, newest_day))
        .collect();
    folder.load_state = LoadState::Loaded;
    nodes.push(folder);
    nodes
}

/// `newest_day` is the newest version's UTC date: versions written that day
/// show their time to the second, which is what tells a burst of commits
/// apart; older days show the date and minute.
fn dataset_version_node(
    parent_id: &str,
    depth: usize,
    version: sqlly_services::metadata::DatasetVersionNode,
    newest_day: Option<chrono::NaiveDate>,
) -> TreeNode {
    let version_number = version.version.to_string();
    let mut node = TreeNode::new(
        format!("{parent_id}:version:{}", version.version),
        "",
        NodeKind::DatasetVersion(version.clone()),
        depth,
    );
    // The title stays the bare "v21" so a narrow rail never cuts it; the
    // current head says so at the front of its detail instead.
    node.set_localized_title(move || {
        crate::localization::format(
            "lance.versions.version_title",
            &[("version", &version_number)],
        )
    });

    let mut detail = Vec::with_capacity(version.metadata.len() + 2);
    let format = if newest_day == Some(version.timestamp.date_naive()) {
        "%H:%M:%S"
    } else {
        "%Y-%m-%d %H:%M"
    };
    detail.push(version.timestamp.format(format).to_string());
    detail.extend(
        version
            .metadata
            .iter()
            .map(|(key, value)| sanitize_display(&format!("{key}={value}"))),
    );
    if let Some(size) = version.manifest_size {
        detail.push(format!("manifest_size={size}"));
    }
    let detail = detail.join(" · ");
    if version.is_current {
        node.set_localized_detail(move || {
            format!(
                "{} · {detail}",
                crate::localization::text("lance.versions.current_marker")
            )
        });
    } else {
        node.detail = Some(detail);
    }
    node
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn load_children_async(
    services: &Services,
    profile: &ConnectionProfile,
    kind: &NodeKind,
    node_id: &str,
    parent_depth: usize,
    prefs: crate::preferences::DataModelPreferences,
    fk_cache: &ForeignKeyCache,
    redis_filter: Option<&str>,
) -> Result<Vec<TreeNode>, String> {
    let mut children = load_children_unfiltered(
        services,
        profile,
        kind,
        node_id,
        parent_depth,
        prefs,
        fk_cache,
        redis_filter,
    )
    .await?;
    if level_lists_schemas(kind) {
        let database = match kind {
            NodeKind::Database(name) => name.clone(),
            _ => extract_db_from_id(node_id),
        };
        if let Some(hidden) = profile.hidden_schemas_in(&database) {
            prune_hidden_schemas(&mut children, hidden);
        }
    }
    if matches!(kind, NodeKind::Database(_))
        && crate::graph::schema_tree::shows_graph_folder(profile.database_type)
    {
        children.push(crate::graph::schema_tree::folder_node(
            node_id,
            parent_depth + 1,
        ));
    }
    Ok(children)
}

#[allow(clippy::too_many_arguments)]
async fn load_children_unfiltered(
    services: &Services,
    profile: &ConnectionProfile,
    kind: &NodeKind,
    node_id: &str,
    parent_depth: usize,
    prefs: crate::preferences::DataModelPreferences,
    fk_cache: &ForeignKeyCache,
    redis_filter: Option<&str>,
) -> Result<Vec<TreeNode>, String> {
    use crate::preferences::{SchemaDisplayMode, SystemDatabasePlacement};
    let child_depth = parent_depth + 1;
    let db_type = profile.database_type;
    // Redis has no catalog: its tree is the key browser, built from the
    // driver's SCAN walk rather than the metadata service.
    if db_type.is_command_engine() {
        return super::redis::load_redis_children(
            services,
            profile,
            kind,
            node_id,
            child_depth,
            redis_filter,
        )
        .await;
    }
    if db_type.is_document_store() {
        return super::docstore::load_children(services, profile, kind, node_id, child_depth).await;
    }
    if db_type.is_kql()
        && let Some(children) =
            super::kusto::load_children(services, profile, kind, node_id, child_depth).await
    {
        return children;
    }
    match kind {
        NodeKind::Server { .. } => {
            // Connect on demand and list databases as this server's children.
            let dbs = services
                .connections
                .list_databases(profile)
                .await
                .map_err(|e| e.to_string())?;
            let make_db = |db: sqlly_core::DatabaseSummary, depth: usize| {
                let mut node = TreeNode::new(
                    format!("{node_id}:db:{}", escape_id_segment(&db.name)),
                    db.name.clone(),
                    NodeKind::Database(db.name),
                    depth,
                );
                if db_type.is_kql() {
                    node.detail = super::kusto::access_mode(&db.state);
                }
                node
            };
            let is_system = |name: &str| is_system_database(name, db_type);
            match prefs.system_databases {
                SystemDatabasePlacement::Inline => {
                    Ok(dbs.into_iter().map(|db| make_db(db, child_depth)).collect())
                }
                SystemDatabasePlacement::Hidden => Ok(dbs
                    .into_iter()
                    .filter(|db| !is_system(&db.name))
                    .map(|db| make_db(db, child_depth))
                    .collect()),
                SystemDatabasePlacement::Folder => {
                    let (system, user): (Vec<_>, Vec<_>) =
                        dbs.into_iter().partition(|db| is_system(&db.name));
                    let mut children: Vec<TreeNode> = user
                        .into_iter()
                        .map(|db| make_db(db, child_depth))
                        .collect();
                    if !system.is_empty() {
                        let mut folder = TreeNode::new(
                            format!("{node_id}:sysdbs"),
                            crate::localization::text(
                                "explorer.schema_tree.system_databases_folder",
                            ),
                            NodeKind::SystemDatabasesFolder,
                            child_depth,
                        );
                        folder.load_state = LoadState::Loaded;
                        folder.children = system
                            .into_iter()
                            .map(|db| make_db(db, child_depth + 1))
                            .collect();
                        children.push(folder);
                    }
                    Ok(children)
                }
            }
        }
        // Children are preloaded when the folder is built; nothing to fetch.
        NodeKind::SystemDatabasesFolder
        | NodeKind::SystemSchemasFolder
        | NodeKind::EmptySchemasFolder
        | NodeKind::PropertyGraph { .. }
        | NodeKind::PropertyGraphPart { .. } => Ok(Vec::new()),
        NodeKind::PropertyGraphsFolder => {
            crate::graph::schema_tree::load_graph_folder(
                services,
                profile,
                &extract_db_from_id(node_id),
                node_id,
                child_depth,
            )
            .await
        }
        NodeKind::Database(db_name) => match schema_display(&prefs, db_type) {
            SchemaDisplayMode::FlatPrefixed => {
                let mut folders = object_folders_for_db(node_id, child_depth, db_type);
                if db_type == DatabaseType::LanceDb
                    && let Some(ns_folder) = super::lance_load::load_root_namespaces_folder(
                        profile,
                        node_id,
                        child_depth,
                    )
                    .await
                {
                    folders.push(ns_folder);
                }
                Ok(folders)
            }
            SchemaDisplayMode::SchemaFolders => {
                use crate::preferences::{GeneralSchemaPlacement, SystemSchemaPlacement};
                let mut schemas = services
                    .metadata
                    .list_schemas_with_counts(profile, db_name)
                    .await
                    .map_err(|e| e.to_string())?;
                schemas.sort_by(|a, b| cmp_object_names(("", &a.0), ("", &b.0)));
                // Unknown counts (backend without the counts query) are
                // treated as non-empty so nothing silently disappears.
                let is_empty = |count: &Option<u64>| *count == Some(0);
                let make_schema = |schema: String, depth: usize| {
                    TreeNode::new(
                        format!("{node_id}:sch:{}", escape_id_segment(&schema)),
                        schema.clone(),
                        NodeKind::SchemaFolder { schema },
                        depth,
                    )
                };
                let make_group = |suffix: &str, title: &'static str, kind: NodeKind| {
                    TreeNode::new(
                        format!("{node_id}:{suffix}"),
                        crate::localization::text(title),
                        kind,
                        child_depth,
                    )
                };

                let (system, general): (Vec<_>, Vec<_>) = schemas
                    .into_iter()
                    .partition(|(name, _)| is_system_schema(name, db_type));

                let mut children: Vec<TreeNode> = Vec::new();
                let mut empty_general: Vec<TreeNode> = Vec::new();
                for (name, count) in general {
                    match prefs.general_schemas {
                        GeneralSchemaPlacement::Show => {
                            children.push(make_schema(name, child_depth));
                        }
                        GeneralSchemaPlacement::ShowIfNotEmpty => {
                            if !is_empty(&count) {
                                children.push(make_schema(name, child_depth));
                            }
                        }
                        GeneralSchemaPlacement::ShowWithEmptyFolder => {
                            if is_empty(&count) {
                                empty_general.push(make_schema(name, child_depth + 1));
                            } else {
                                children.push(make_schema(name, child_depth));
                            }
                        }
                    }
                }
                if !empty_general.is_empty() {
                    let mut folder = make_group(
                        "emptyschemas",
                        "explorer.schema_tree.empty_schemas_folder",
                        NodeKind::EmptySchemasFolder,
                    );
                    folder.load_state = LoadState::Loaded;
                    folder.children = empty_general;
                    children.push(folder);
                }

                match prefs.system_schemas {
                    SystemSchemaPlacement::Hidden => {}
                    SystemSchemaPlacement::OnlyIfNotEmpty => {
                        for (name, count) in system {
                            if !is_empty(&count) {
                                children.push(make_schema(name, child_depth));
                            }
                        }
                    }
                    SystemSchemaPlacement::Folder => {
                        let system_children: Vec<TreeNode> = system
                            .into_iter()
                            .map(|(name, _)| make_schema(name, child_depth + 1))
                            .collect();
                        if !system_children.is_empty() {
                            let mut folder = make_group(
                                "sysschemas",
                                "explorer.schema_tree.system_schemas_folder",
                                NodeKind::SystemSchemasFolder,
                            );
                            folder.load_state = LoadState::Loaded;
                            folder.children = system_children;
                            children.push(folder);
                        }
                    }
                }
                if db_type == DatabaseType::LanceDb
                    && let Some(ns_folder) = super::lance_load::load_root_namespaces_folder(
                        profile,
                        node_id,
                        child_depth,
                    )
                    .await
                {
                    children.push(ns_folder);
                }
                Ok(children)
            }
        },
        NodeKind::SchemaFolder { .. } => Ok(object_folders_for_db(node_id, child_depth, db_type)),
        NodeKind::TablesFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut tables = services
                .metadata
                .list_tables(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut tables);
            Ok(listed_table_nodes(
                node_id,
                tables,
                child_depth,
                schema_scope.is_some() || db_type.is_dax(),
            ))
        }
        NodeKind::PartitionsFolder { schema, table } => {
            // Normally built alongside the Tables listing; this path serves a
            // refresh of the folder itself, re-reading the same listing.
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut tables = services
                .metadata
                .list_tables(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut tables);
            let mut layout =
                partition_layout(tables, metadata_table_key, |t| t.partition_of.clone());
            let parts = layout
                .children
                .remove(&(schema.clone(), table.clone()))
                .unwrap_or_default();
            Ok(parts
                .into_iter()
                .map(|t| {
                    listed_table_node(
                        node_id,
                        t,
                        child_depth,
                        schema_scope.is_some(),
                        &mut layout.children,
                    )
                })
                .collect())
        }
        NodeKind::ViewsFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut views = services
                .metadata
                .list_views(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut views);
            Ok(views
                .into_iter()
                .map(|v| {
                    let schema = v.schema.clone().unwrap_or_default();
                    let name = v.name;
                    TreeNode::new(
                        format!(
                            "{node_id}:v:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&name)
                        ),
                        object_title(&schema, &name, schema_scope.is_some()),
                        NodeKind::View { schema, name },
                        child_depth,
                    )
                })
                .collect())
        }
        NodeKind::ProgrammabilityFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut procs = services
                .metadata
                .list_programmable_objects(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            if profile.database_type == DatabaseType::Oracle {
                // Packages have their own folder, and triggers are listed
                // under their table and in Database Triggers.
                procs.retain(|p| {
                    p.kind != ObjectKind::Trigger
                        && p.detail.as_deref()
                            != Some(sqlly_intel::metadata::PACKAGE_ROUTINE_LANGUAGE)
                });
            }
            sort_listed_objects(&mut procs);
            // User-defined types sit in their own lazy folder, ahead of the
            // procedure/function rows like SSMS's Programmability layout.
            let mut children = vec![TreeNode::new(
                format!("{node_id}:types"),
                crate::localization::text("explorer.schema_tree.types_folder"),
                NodeKind::TypesFolder,
                child_depth,
            )];
            children.extend(procs.into_iter().map(|p| {
                let schema = p.schema.clone().unwrap_or_default();
                let name = p.name;
                let kind = match p.kind {
                    ObjectKind::ScalarFunction | ObjectKind::TableFunction => NodeKind::Function {
                        schema: schema.clone(),
                        name: name.clone(),
                    },
                    _ => NodeKind::Procedure {
                        schema: schema.clone(),
                        name: name.clone(),
                    },
                };
                let prefix = match &kind {
                    NodeKind::Function { .. } => "f",
                    _ => "p",
                };
                TreeNode::new(
                    format!(
                        "{node_id}:{prefix}:{}:{}",
                        escape_id_segment(&schema),
                        escape_id_segment(&name)
                    ),
                    object_title(&schema, &name, schema_scope.is_some()),
                    kind,
                    child_depth,
                )
            }));
            Ok(children)
        }
        NodeKind::IndexesFolder { schema, table } => {
            let db = extract_db_from_id(node_id);
            let indexes = services
                .metadata
                .list_indexes(profile, &db, schema, table)
                .await
                .map_err(|e| e.to_string())?;
            Ok(indexes
                .into_iter()
                .map(|i| {
                    let mut n = TreeNode::new(
                        format!("{node_id}:ix:{}", escape_id_segment(&i.name)),
                        i.name.clone(),
                        NodeKind::Index {
                            schema: schema.clone(),
                            table: table.clone(),
                            name: i.name,
                        },
                        child_depth,
                    );
                    n.detail = i.detail;
                    n
                })
                .collect())
        }
        NodeKind::LanceFolder { table, content } => {
            let listing = super::lance_load::load_lance_folder(profile, table, *content).await?;
            Ok(super::lance_load::folder_nodes(
                listing,
                node_id,
                child_depth,
            ))
        }
        NodeKind::VersionsFolder { schema, table } => {
            let db = extract_db_from_id(node_id);
            let versions = match services
                .metadata
                .list_dataset_versions(profile, &db, schema, table)
                .await
            {
                Ok(versions) => versions,
                Err(error) => {
                    let key = match &error {
                        sqlly_core::StudioError::CapabilityNotSupported(_)
                        | sqlly_core::StudioError::CapabilityNotSupportedMessage(_)
                        | sqlly_core::StudioError::NotImplemented(_) => {
                            Some("lance.metadata.unsupported")
                        }
                        sqlly_core::StudioError::PermissionDenied(_)
                        | sqlly_core::StudioError::PermissionDeniedMessage(_) => {
                            Some("lance.metadata.permission_denied")
                        }
                        sqlly_core::StudioError::Io(error)
                            if error.kind() == std::io::ErrorKind::PermissionDenied =>
                        {
                            Some("lance.metadata.permission_denied")
                        }
                        _ => None,
                    };
                    if let Some(key) = key {
                        return Ok(vec![lance_metadata_state_node(
                            node_id,
                            child_depth,
                            key,
                            Some(error.to_string()),
                        )]);
                    }
                    return Err(error.to_string());
                }
            };
            if versions.is_empty() {
                return Ok(vec![lance_metadata_state_node(
                    node_id,
                    child_depth,
                    "lance.versions.no_versions",
                    None,
                )]);
            }
            Ok(version_nodes(node_id, child_depth, versions, schema, table))
        }
        NodeKind::StatisticsFolder { schema, table } => {
            let db = extract_db_from_id(node_id);
            let stats = services
                .metadata
                .list_statistics(profile, &db, schema, table)
                .await
                .map_err(|e| e.to_string())?;
            Ok(stats
                .into_iter()
                .map(|s| {
                    let mut n = TreeNode::new(
                        format!("{node_id}:st:{}", escape_id_segment(&s.name)),
                        s.name.clone(),
                        NodeKind::Statistic {
                            schema: schema.clone(),
                            table: table.clone(),
                            name: s.name,
                        },
                        child_depth,
                    );
                    n.detail = s.detail;
                    n
                })
                .collect())
        }
        NodeKind::ForeignKeysFolder { schema, table } => {
            let db = extract_db_from_id(node_id);
            // One DB-wide fetch gives both directions: keys this table declares
            // (outgoing) and keys other tables aim back at it (incoming).
            let rows = fk_cache
                .foreign_keys(services, profile, &db)
                .await
                .map_err(|e| e.to_string())?;
            let eq = |a: &str, b: &str| a.eq_ignore_ascii_case(b);

            // One relationship per FK constraint, not per column pair: group the
            // column rows (which arrive in `constraint_column_id` order) so a
            // composite key renders `ColA, ColB → RefA, RefB` on a single node.
            pub(crate) struct FkGroup {
                outgoing: bool,
                // The constraint's own schema + name. A FK name is unique only
                // within its owning (child-table) schema, so both are needed to
                // key it — otherwise a `dbo.FK_X` and a `sales.FK_X` touching the
                // same table would merge into one wrong node.
                owner_schema: String,
                constraint_name: String,
                other_schema: String,
                other_table: String,
                // (this-table column, other-table column), in key order.
                pairs: Vec<(String, String)>,
            }
            let mut order: Vec<(String, String)> = Vec::new();
            let mut groups: std::collections::HashMap<(String, String), FkGroup> =
                std::collections::HashMap::new();
            for fk in rows.iter() {
                let outgoing = eq(&fk.from_schema, schema) && eq(&fk.from_table, table);
                let incoming = eq(&fk.to_schema, schema) && eq(&fk.to_table, table);
                if !outgoing && !incoming {
                    continue;
                }
                // The constraint is owned by its child (referencing) table, whose
                // schema is `from_schema` regardless of direction.
                let key = (fk.from_schema.clone(), fk.constraint_name.clone());
                // A self-referencing key (both sides this table) is shown once,
                // as outgoing.
                let group = groups.entry(key.clone()).or_insert_with(|| {
                    order.push(key.clone());
                    if outgoing {
                        FkGroup {
                            outgoing: true,
                            owner_schema: fk.from_schema.clone(),
                            constraint_name: fk.constraint_name.clone(),
                            other_schema: fk.to_schema.clone(),
                            other_table: fk.to_table.clone(),
                            pairs: Vec::new(),
                        }
                    } else {
                        FkGroup {
                            outgoing: false,
                            owner_schema: fk.from_schema.clone(),
                            constraint_name: fk.constraint_name.clone(),
                            other_schema: fk.from_schema.clone(),
                            other_table: fk.from_table.clone(),
                            pairs: Vec::new(),
                        }
                    }
                });
                if group.outgoing {
                    group
                        .pairs
                        .push((fk.from_column.clone(), fk.to_column.clone()));
                } else {
                    group
                        .pairs
                        .push((fk.to_column.clone(), fk.from_column.clone()));
                }
            }

            let children: Vec<TreeNode> = order
                .into_iter()
                .map(|key| {
                    let group = &groups[&key];
                    let this_cols = group
                        .pairs
                        .iter()
                        .map(|(a, _)| a.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let other_cols = group
                        .pairs
                        .iter()
                        .map(|(_, b)| b.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let title = format!("{}.{}", group.other_schema, group.other_table);
                    let detail = if group.outgoing {
                        format!("{this_cols} → {other_cols}")
                    } else {
                        format!("{this_cols} ← {other_cols}")
                    };
                    // Id from the constraint's full identity (owner schema +
                    // name), so unrelated FK changes never renumber this node
                    // (stable expansion/selection) and same-named constraints in
                    // different schemas get distinct ids.
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:fk:{}:{}.{}",
                            if group.outgoing { "out" } else { "in" },
                            escape_id_segment(&group.owner_schema),
                            escape_id_segment(&group.constraint_name)
                        ),
                        title,
                        NodeKind::ForeignKey {
                            outgoing: group.outgoing,
                        },
                        child_depth,
                    );
                    n.detail = Some(detail);
                    n
                })
                .collect();
            Ok(children)
        }
        NodeKind::TypesFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut types = services
                .metadata
                .list_types(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut types);
            Ok(types
                .into_iter()
                .map(|t| {
                    let schema = t.schema.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:ty:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&t.name)
                        ),
                        object_title(&schema, &t.name, schema_scope.is_some()),
                        NodeKind::Type {
                            schema,
                            name: t.name,
                        },
                        child_depth,
                    );
                    n.detail = t.detail;
                    n
                })
                .collect())
        }
        NodeKind::DatabaseTriggersFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut triggers = services
                .metadata
                .list_database_triggers(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut triggers);
            Ok(triggers
                .into_iter()
                .map(|t| {
                    let schema = t.schema.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:tr:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&t.name)
                        ),
                        object_title(&schema, &t.name, schema_scope.is_some()),
                        NodeKind::Trigger {
                            schema,
                            table: None,
                            name: t.name,
                        },
                        child_depth,
                    );
                    n.detail = t.detail;
                    n
                })
                .collect())
        }
        NodeKind::SequencesFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut sequences = services
                .metadata
                .list_sequences(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut sequences);
            Ok(sequences
                .into_iter()
                .map(|s| {
                    let schema = s.schema.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:sq:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&s.name)
                        ),
                        object_title(&schema, &s.name, schema_scope.is_some()),
                        NodeKind::Sequence {
                            schema,
                            name: s.name,
                        },
                        child_depth,
                    );
                    n.detail = s.detail;
                    n
                })
                .collect())
        }
        NodeKind::SynonymsFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut synonyms = services
                .metadata
                .list_synonyms(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut synonyms);
            Ok(synonyms
                .into_iter()
                .map(|s| {
                    let schema = s.schema.clone().unwrap_or_default();
                    let base_object = s.detail.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:syn:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&s.name)
                        ),
                        object_title(&schema, &s.name, schema_scope.is_some()),
                        NodeKind::Synonym {
                            schema,
                            name: s.name,
                            base_object: base_object.clone(),
                        },
                        child_depth,
                    );
                    n.detail = Some(base_object);
                    n
                })
                .collect())
        }
        NodeKind::ExtensionsFolder => {
            let db = extract_db_from_id(node_id);
            let mut extensions = services
                .metadata
                .list_extensions(profile, &db)
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut extensions);
            Ok(extensions
                .into_iter()
                .map(|e| {
                    let version = e.detail.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!("{node_id}:ext:{}", escape_id_segment(&e.name)),
                        e.name.clone(),
                        NodeKind::Extension {
                            name: e.name,
                            version: version.clone(),
                        },
                        child_depth,
                    );
                    n.detail = Some(version);
                    n
                })
                .collect())
        }
        NodeKind::ExternalTablesFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut tables = services
                .metadata
                .list_external_tables(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut tables);
            Ok(tables
                .into_iter()
                .map(|t| {
                    let schema = t.schema.clone().unwrap_or_default();
                    let name = t.name;
                    TreeNode::new(
                        format!(
                            "{node_id}:xt:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&name)
                        ),
                        object_title(&schema, &name, schema_scope.is_some()),
                        NodeKind::ExternalTable { schema, name },
                        child_depth,
                    )
                })
                .collect())
        }
        NodeKind::PackagesFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut packages = services
                .metadata
                .list_packages(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut packages);
            Ok(packages
                .into_iter()
                .map(|p| {
                    let schema = p.schema.clone().unwrap_or_default();
                    let name = p.name;
                    TreeNode::new(
                        format!(
                            "{node_id}:pkg:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&name)
                        ),
                        object_title(&schema, &name, schema_scope.is_some()),
                        NodeKind::Package { schema, name },
                        child_depth,
                    )
                })
                .collect())
        }
        NodeKind::EventsFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut events = services
                .metadata
                .list_events(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut events);
            Ok(events
                .into_iter()
                .map(|e| {
                    let schema = e.schema.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:ev:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&e.name)
                        ),
                        object_title(&schema, &e.name, schema_scope.is_some()),
                        NodeKind::Event {
                            schema,
                            name: e.name,
                        },
                        child_depth,
                    );
                    n.detail = e.detail;
                    n
                })
                .collect())
        }
        NodeKind::MaterializedViewsFolder => {
            let db = extract_db_from_id(node_id);
            let schema_scope = extract_schema_from_id(node_id);
            let mut matviews = services
                .metadata
                .list_materialized_views(profile, &db, schema_scope.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            sort_listed_objects(&mut matviews);
            Ok(matviews
                .into_iter()
                .map(|v| {
                    let schema = v.schema.clone().unwrap_or_default();
                    let mut n = TreeNode::new(
                        format!(
                            "{node_id}:mv:{}:{}",
                            escape_id_segment(&schema),
                            escape_id_segment(&v.name)
                        ),
                        object_title(&schema, &v.name, schema_scope.is_some()),
                        NodeKind::MaterializedView {
                            schema,
                            name: v.name,
                        },
                        child_depth,
                    );
                    n.detail = v.detail;
                    n
                })
                .collect())
        }
        NodeKind::TriggersFolder { schema, table } => {
            let db = extract_db_from_id(node_id);
            let triggers = services
                .metadata
                .list_triggers(profile, &db, schema, table)
                .await
                .map_err(|e| e.to_string())?;
            Ok(triggers
                .into_iter()
                .map(|t| {
                    let mut n = TreeNode::new(
                        format!("{node_id}:tr:{}", escape_id_segment(&t.name)),
                        t.name.clone(),
                        NodeKind::Trigger {
                            schema: schema.clone(),
                            table: Some(table.clone()),
                            name: t.name,
                        },
                        child_depth,
                    );
                    n.detail = t.detail;
                    n
                })
                .collect())
        }
        NodeKind::ConstraintsFolder { schema, table } => {
            let db = extract_db_from_id(node_id);
            let constraints = services
                .metadata
                .list_constraints(profile, &db, schema, table)
                .await
                .map_err(|e| e.to_string())?;
            Ok(constraints
                .into_iter()
                .filter_map(|c| {
                    let type_desc = c.detail.as_deref().unwrap_or_default();
                    if type_desc.contains("PRIMARY_KEY") || type_desc.contains("FOREIGN_KEY") {
                        return None;
                    }
                    let kind = if type_desc.contains("CHECK") {
                        ConstraintKind::Check
                    } else if type_desc.contains("UNIQUE") {
                        ConstraintKind::Unique
                    } else {
                        ConstraintKind::Other
                    };
                    let mut n = TreeNode::new(
                        format!("{node_id}:ck:{}", escape_id_segment(&c.name)),
                        c.name.clone(),
                        NodeKind::Constraint {
                            schema: schema.clone(),
                            table: table.clone(),
                            name: c.name,
                            kind,
                        },
                        child_depth,
                    );
                    n.detail = c.detail;
                    Some(n)
                })
                .collect())
        }
        NodeKind::Table { schema, name } => {
            let mut children: Vec<TreeNode> = if profile.database_type == DatabaseType::LanceDb
                && !schema.is_empty()
                && !schema.eq_ignore_ascii_case("main")
            {
                let namespace_path = super::lance_load::parse_namespace_path(schema);
                super::lance_load::load_namespaced_table_columns(profile, &namespace_path, name)
                    .await?
                    .into_iter()
                    .map(|(col_name, detail)| {
                        let mut n = TreeNode::new(
                            format!("{node_id}:c:{}", escape_id_segment(&col_name)),
                            col_name,
                            NodeKind::Column,
                            child_depth,
                        );
                        n.detail = detail;
                        n
                    })
                    .collect()
            } else {
                let db = extract_db_from_id(node_id);
                let columns = services
                    .metadata
                    .list_columns(profile, &db, schema, name)
                    .await
                    .map_err(|e| e.to_string())?;
                columns
                    .into_iter()
                    .map(|c| {
                        let mut n = TreeNode::new(
                            format!("{node_id}:c:{}", escape_id_segment(&c.name)),
                            c.name,
                            NodeKind::Column,
                            child_depth,
                        );
                        n.detail = c.detail;
                        n
                    })
                    .collect()
            };
            if db_type.is_dax() {
                return Ok(children);
            }
            // Folders trail the columns: columns are the everyday drill-down,
            // and a table with no indexes still shows both folders (their own
            // loads report the emptiness instead of hiding it here).
            let mut indexes_folder = TreeNode::new(
                format!("{node_id}:indexes"),
                crate::localization::text("explorer.schema_tree.indexes_folder"),
                NodeKind::IndexesFolder {
                    schema: schema.clone(),
                    table: name.clone(),
                },
                child_depth,
            );
            if profile.database_type.is_lance() {
                indexes_folder.set_localized_title(|| {
                    crate::localization::text("lance.explorer.indexes_folder")
                });
            }
            children.push(indexes_folder);
            if profile.database_type.is_lance() {
                let lance_folder = |content: super::lance_menu::LanceFolderContent| {
                    let mut folder = TreeNode::new(
                        format!("{node_id}:{}", content.glyph().to_ascii_lowercase()),
                        "",
                        NodeKind::LanceFolder {
                            table: name.clone(),
                            content,
                        },
                        child_depth,
                    );
                    folder.set_localized_title(move || {
                        crate::localization::text(content.title_key())
                    });
                    folder
                };
                // Named tags and branches lead: they are what people look
                // for, ahead of the numbered version list.
                children.push(lance_folder(super::lance_menu::LanceFolderContent::Refs));
                children.push(TreeNode::new(
                    format!("{node_id}:versions"),
                    crate::localization::text("lance.explorer.versions_folder"),
                    NodeKind::VersionsFolder {
                        schema: schema.clone(),
                        table: name.clone(),
                    },
                    child_depth,
                ));
                children.push(lance_folder(
                    super::lance_menu::LanceFolderContent::Experiments,
                ));
                // Fragments are a raw-dataset concept; a LanceDB table hides them.
                if profile.database_type == DatabaseType::Lance {
                    children.push(lance_folder(
                        super::lance_menu::LanceFolderContent::Fragments,
                    ));
                }
                return Ok(children);
            }
            if profile.database_type != DatabaseType::ClickHouse {
                children.push(TreeNode::new(
                    format!("{node_id}:statistics"),
                    crate::localization::text("explorer.schema_tree.statistics_folder"),
                    NodeKind::StatisticsFolder {
                        schema: schema.clone(),
                        table: name.clone(),
                    },
                    child_depth,
                ));
                children.push(TreeNode::new(
                    format!("{node_id}:foreignkeys"),
                    crate::localization::text("explorer.schema_tree.foreign_keys_folder"),
                    NodeKind::ForeignKeysFolder {
                        schema: schema.clone(),
                        table: name.clone(),
                    },
                    child_depth,
                ));
                children.push(TreeNode::new(
                    format!("{node_id}:triggers"),
                    crate::localization::text("explorer.schema_tree.table_triggers_folder"),
                    NodeKind::TriggersFolder {
                        schema: schema.clone(),
                        table: name.clone(),
                    },
                    child_depth,
                ));
            }
            children.push(TreeNode::new(
                format!("{node_id}:constraints"),
                crate::localization::text("explorer.schema_tree.constraints_folder"),
                NodeKind::ConstraintsFolder {
                    schema: schema.clone(),
                    table: name.clone(),
                },
                child_depth,
            ));
            Ok(children)
        }
        NodeKind::MaterializedView { schema, name } => {
            let db = extract_db_from_id(node_id);
            let columns = services
                .metadata
                .list_columns(profile, &db, schema, name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(columns
                .into_iter()
                .map(|c| {
                    let mut n = TreeNode::new(
                        format!("{node_id}:c:{}", escape_id_segment(&c.name)),
                        c.name,
                        NodeKind::Column,
                        child_depth,
                    );
                    n.detail = c.detail;
                    n
                })
                .collect())
        }
        NodeKind::View { schema, name } | NodeKind::ExternalTable { schema, name } => {
            let db = extract_db_from_id(node_id);
            let columns = services
                .metadata
                .list_columns(profile, &db, schema, name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(columns
                .into_iter()
                .map(|c| {
                    let mut n = TreeNode::new(
                        format!("{node_id}:c:{}", escape_id_segment(&c.name)),
                        c.name,
                        NodeKind::Column,
                        child_depth,
                    );
                    n.detail = c.detail;
                    n
                })
                .collect())
        }
        NodeKind::Procedure { schema, name } | NodeKind::Function { schema, name } => {
            let db = extract_db_from_id(node_id);
            let params = services
                .metadata
                .list_procedure_parameters(profile, &db, schema, name)
                .await
                .map_err(|e| e.to_string())?;
            Ok(params
                .into_iter()
                .map(|p| {
                    let mut n = TreeNode::new(
                        format!("{node_id}:param:{}", escape_id_segment(&p.name)),
                        p.name.clone(),
                        NodeKind::Parameter {
                            data_type: p.data_type.clone(),
                            is_output: p.is_output,
                        },
                        child_depth,
                    );
                    n.detail = Some(if p.is_output {
                        format!("{} OUTPUT", p.data_type)
                    } else {
                        p.data_type.clone()
                    });
                    n
                })
                .collect())
        }
        _ => Ok(Vec::new()),
    }
}

/// Escape a user-supplied identifier for embedding in a `:`-delimited node id.
///
/// SQL Server identifiers may legally contain a colon — `CREATE DATABASE
/// [Sales:2024]` is valid — and node ids are colon-delimited and parsed by
/// splitting on it. Unescaped, a database named `Sales:2024` produced the id
/// `srv:{uuid}:db:Sales:2024`, which [`extract_db_from_id`] read back as
/// `Sales`, and every metadata query under that node then ran against the wrong
/// database (or failed). `%` is escaped first so the encoding is reversible.
pub(crate) fn escape_id_segment(segment: &str) -> String {
    segment.replace('%', "%25").replace(':', "%3A")
}

/// Build the (`name`, `qualified`) clipboard payloads for a copy action from
/// already-resolved parts. `name` is the raw leaf identifier; `qualified` chains
/// the present segments (`schema` → `parent` → `leaf`), each quoted in the
/// connection's own style via [`DatabaseType::quote_identifier`] — `[x]` on
/// SQL Server, `"x"` on PostgreSQL/SQLite/DuckDB/Oracle, `` `x` `` on the MySQL
/// family and ClickHouse — with embedded closers escaped, so a name containing
/// spaces, dots, quote characters, or a reserved word stays a single valid
/// identifier. Every segment is quoted, matching drag-to-editor.
/// A `qualified` of `None` means the caller supplied no schema or parent, so
/// there is nothing to qualify with (e.g. a schema/database folder).
pub(crate) fn copy_names(
    db: DatabaseType,
    schema: Option<&str>,
    parent: Option<&str>,
    leaf: &str,
) -> (String, Option<String>) {
    let q = |part: &str| db.quote_identifier(part);
    let qualified = match (schema, parent) {
        (Some(s), Some(p)) => Some(format!("{}.{}.{}", q(s), q(p), q(leaf))),
        (Some(s), None) => Some(format!("{}.{}", q(s), q(leaf))),
        (None, Some(p)) => Some(format!("{}.{}", q(p), q(leaf))),
        (None, None) => None,
    };
    (leaf.to_string(), qualified)
}

/// Resolve the copy payloads for a node: its raw leaf name and a fully
/// engine-quoted qualified identifier (see [`copy_names`]). Leaf kinds whose own
/// [`NodeKind`] carries no name (columns, parameters, foreign keys) are
/// qualified by walking to their owning table/routine in `roots`.
pub(crate) fn copy_identity_for(
    db: DatabaseType,
    roots: &[TreeNode],
    node_id: &str,
    kind: &NodeKind,
) -> (Option<String>, Option<String>) {
    // The raw leaf name, straight off the node (never the sanitized title).
    let leaf = || find_node_any(roots, node_id).map(|n| n.title.clone());
    let (name, qualified) = match kind {
        NodeKind::Table { schema, name }
        | NodeKind::View { schema, name }
        | NodeKind::Procedure { schema, name }
        | NodeKind::Function { schema, name }
        | NodeKind::Type { schema, name } => copy_names(db, Some(schema), None, name),
        NodeKind::Index {
            schema,
            table,
            name,
        }
        | NodeKind::Statistic {
            schema,
            table,
            name,
        } => copy_names(db, Some(schema), Some(table), name),
        NodeKind::Trigger { schema, name, .. } => copy_names(db, Some(schema), None, name),
        NodeKind::DatasetVersion(version) => (version.version.to_string(), None),
        NodeKind::Constraint {
            schema,
            table,
            name,
            ..
        } => copy_names(db, Some(schema), Some(table), name),
        NodeKind::Sequence { schema, name }
        | NodeKind::Synonym { schema, name, .. }
        | NodeKind::Event { schema, name }
        | NodeKind::Package { schema, name }
        | NodeKind::ExternalTable { schema, name } => copy_names(db, Some(schema), None, name),
        NodeKind::MaterializedView { schema, name } => copy_names(db, Some(schema), None, name),
        NodeKind::Extension { name, .. } => copy_names(db, None, None, name),
        NodeKind::Column | NodeKind::Parameter { .. } => {
            let Some(leaf) = leaf() else {
                return (None, None);
            };
            // The owning table/routine carries the schema + object name.
            match find_parent(roots, node_id).map(|p| &p.kind) {
                Some(
                    NodeKind::Table { schema, name }
                    | NodeKind::View { schema, name }
                    | NodeKind::Procedure { schema, name }
                    | NodeKind::Function { schema, name },
                ) => copy_names(db, Some(schema), Some(name), &leaf),
                _ => (leaf, None),
            }
        }
        NodeKind::ForeignKey { .. } => {
            let Some(leaf) = leaf() else {
                return (None, None);
            };
            // The FK's parent is its table's Foreign Keys folder, which carries
            // the owning table's schema + name.
            match find_parent(roots, node_id).map(|p| &p.kind) {
                Some(NodeKind::ForeignKeysFolder { schema, table }) => {
                    copy_names(db, Some(schema), Some(table), &leaf)
                }
                _ => (leaf, None),
            }
        }
        // A schema or database folder has a canonical name but nothing to
        // qualify it with; copy the name, omit the qualified form.
        NodeKind::SchemaFolder { schema } => (schema.clone(), None),
        NodeKind::Database(db) => (db.clone(), None),
        // Redis: a folder copies its full prefix (the row shows only the last
        // segment), a key its exact name.
        NodeKind::RedisKeyFolder { prefix } => (prefix.clone(), None),
        NodeKind::RedisKey { key, .. } => (key.clone(), None),
        // Everything else — servers, grouping folders, Azure nodes, group
        // headers — has no qualified form, but every node still shows a name
        // and every name is copyable. Fall back to the node's own title.
        _ => {
            let Some(leaf) = leaf() else {
                return (None, None);
            };
            (leaf, None)
        }
    };
    (Some(name), qualified)
}

/// Find the parent of `id` anywhere in the tree (regardless of expansion), i.e.
/// the node whose direct children include `id`. Used to qualify a column /
/// parameter / foreign-key leaf by its owning table or routine, which the leaf's
/// own [`NodeKind`] does not carry.
pub(crate) fn find_parent<'a>(nodes: &'a [TreeNode], id: &str) -> Option<&'a TreeNode> {
    for node in nodes {
        if node.children.iter().any(|c| c.id == id) {
            return Some(node);
        }
        if let Some(found) = find_parent(&node.children, id) {
            return Some(found);
        }
    }
    None
}

/// Inverse of [`escape_id_segment`]. `%3A` before `%25`, or a literal `%3A`
/// typed into an object name would decode as a colon.
pub(crate) fn unescape_id_segment(segment: &str) -> String {
    segment.replace("%3A", ":").replace("%25", "%")
}

/// Extract the database name from a node id like
/// `srv:{uuid}:db:master` or `srv:{uuid}:db:master:tables`. Returns "" when the
/// id carries no `:db:` segment.
pub(crate) fn extract_db_from_id(id: &str) -> String {
    id.split(":db:")
        .nth(1)
        .and_then(|s| s.split(':').next())
        .map(unescape_id_segment)
        .unwrap_or_default()
}

/// The schema scope embedded in a node id (`…:sch:{schema}:…`) when the
/// schema-folders display mode built this subtree. `None` in flat mode.
pub(crate) fn extract_schema_from_id(id: &str) -> Option<String> {
    id.split(":sch:")
        .nth(1)
        .and_then(|s| s.split(':').next())
        .filter(|s| !s.is_empty())
        .map(unescape_id_segment)
}

/// Snapshot every node's expansion state in a subtree, keyed by id.
pub(crate) fn collect_expansion(
    nodes: &[TreeNode],
    out: &mut std::collections::HashMap<String, bool>,
) {
    for node in nodes {
        out.insert(node.id.clone(), node.expanded);
        collect_expansion(&node.children, out);
    }
}

/// Re-apply remembered expansion to a freshly rebuilt subtree. Nodes with no
/// entry keep whatever the builder gave them, so newly discovered ones still
/// open by default.
pub(crate) fn apply_expansion(
    nodes: &mut [TreeNode],
    remembered: &std::collections::HashMap<String, bool>,
) {
    for node in nodes.iter_mut() {
        if let Some(&expanded) = remembered.get(&node.id) {
            node.expanded = expanded;
        }
        apply_expansion(&mut node.children, remembered);
    }
}

/// Collect the ids of every expanded node in a subtree (depth-first), used to
/// restore the drill-down after a refresh drops and re-fetches the subtree.
pub(crate) fn collect_expanded_ids(
    nodes: &[TreeNode],
    out: &mut std::collections::HashSet<String>,
) {
    for node in nodes {
        if node.expanded {
            out.insert(node.id.clone());
        }
        collect_expanded_ids(&node.children, out);
    }
}

/// Collapse every node in the tree without dropping cached children, so the
/// next expand is instant.
pub(crate) fn collapse_all_nodes(nodes: &mut [TreeNode]) {
    for node in nodes.iter_mut() {
        node.expanded = false;
        collapse_all_nodes(&mut node.children);
    }
}

/// Connection-row health: green when we verified we can talk to this server,
/// amber while a load is in flight, red after a failure to reach it. Idle
/// (disconnected) servers show no status dot (environment color still can).
/// Derived purely from the node's own state — which server is "active" for
/// the focused query window plays no part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerHealth {
    Connected,
    Connecting,
    Failed,
    /// Persisted last-known green from a previous session — rendered dimmed.
    StaleConnected,
    /// Persisted last-known red from a previous session — rendered dimmed.
    StaleFailed,
}

pub(crate) fn server_health(
    kind: &NodeKind,
    load_state: &LoadState,
    connection: super::ConnectionState,
) -> Option<ServerHealth> {
    if !matches!(kind, NodeKind::Server { .. } | NodeKind::AzureSqlServer) {
        return None;
    }
    match load_state {
        LoadState::Loading => Some(ServerHealth::Connecting),
        LoadState::Failed(_) | LoadState::PermissionDenied(_) => Some(ServerHealth::Failed),
        _ => match connection {
            super::ConnectionState::Connected => Some(ServerHealth::Connected),
            super::ConnectionState::Unreachable => Some(ServerHealth::Failed),
            super::ConnectionState::StaleConnected => Some(ServerHealth::StaleConnected),
            super::ConnectionState::StaleUnreachable => Some(ServerHealth::StaleFailed),
            super::ConnectionState::Disconnected => None,
        },
    }
}

/// Collapse a subtree and mark every expandable level unloaded, so the next
/// expand re-fetches children under the current Data Model preferences.
pub(crate) fn reset_subtree_loads(node: &mut TreeNode) {
    if matches!(
        node.kind,
        NodeKind::Server { .. }
            | NodeKind::Database(_)
            | NodeKind::SystemDatabasesFolder
            | NodeKind::SystemSchemasFolder
            | NodeKind::EmptySchemasFolder
            | NodeKind::SchemaFolder { .. }
            | NodeKind::TablesFolder
            | NodeKind::ViewsFolder
            | NodeKind::ProgrammabilityFolder
            | NodeKind::DatabaseTriggersFolder
            | NodeKind::SequencesFolder
            | NodeKind::SynonymsFolder
            | NodeKind::ExtensionsFolder
            | NodeKind::EventsFolder
            | NodeKind::MaterializedViewsFolder
            | NodeKind::PackagesFolder
            | NodeKind::ExternalTablesFolder
    ) {
        node.expanded = false;
        node.load_state = LoadState::Unloaded;
        node.children.clear();
        // A load in flight was built under the old preferences and would
        // rebuild the level in the shape the user just changed away from.
        node.invalidate_pending_load();
        return;
    }
    for child in &mut node.children {
        reset_subtree_loads(child);
    }
}

/// The explorer's one ordering for schemas and schema-owned objects:
/// case-insensitive by schema then name, ties (names differing only by case,
/// legal on case-sensitive servers) broken by the exact spelling so the order
/// is total and stable. Live loads and snapshot hydration both use it, so a
/// database lists the same way whichever filled it — whatever collation the
/// server sorted with (MySQL `lower_case_table_names=0`, Postgres `C`, SQLite
/// `BINARY` all put every upper-case name first).
pub(crate) fn cmp_object_names(a: (&str, &str), b: (&str, &str)) -> std::cmp::Ordering {
    fn fold(s: &str) -> impl Iterator<Item = char> + '_ {
        s.chars().flat_map(char::to_lowercase)
    }
    fold(a.0)
        .cmp(fold(b.0))
        .then_with(|| fold(a.1).cmp(fold(b.1)))
        .then_with(|| a.0.cmp(b.0))
        .then_with(|| a.1.cmp(b.1))
}

/// Sort a server listing of schema-owned objects into [`cmp_object_names`]
/// order. Only for folders whose order carries no meaning of its own —
/// never columns (ordinal), index/key/constraint lists, or FK groups.
fn sort_listed_objects(items: &mut [sqlly_services::metadata::MetadataNode]) {
    items.sort_by(|a, b| {
        cmp_object_names(
            (a.schema.as_deref().unwrap_or_default(), &a.name),
            (b.schema.as_deref().unwrap_or_default(), &b.name),
        )
    });
}

/// A table's (schema, name), the key partitions are grouped by.
pub(crate) type TableKey = (String, String);

/// A Tables listing split into what the folder shows directly and, per
/// partitioned table, its direct partitions (PostgreSQL). Order within each
/// list follows the listing.
pub(crate) struct PartitionLayout<T> {
    pub(crate) top: Vec<T>,
    pub(crate) children: std::collections::HashMap<TableKey, Vec<T>>,
}

/// Group partitions under their parent table. A partition whose parent is not
/// in the listing (a schema-scoped listing whose parent lives in another
/// schema) stays at the top level so it is never lost from the tree.
pub(crate) fn partition_layout<T>(
    items: Vec<T>,
    key: impl Fn(&T) -> TableKey,
    parent: impl Fn(&T) -> Option<TableKey>,
) -> PartitionLayout<T> {
    let present: std::collections::HashSet<TableKey> = items.iter().map(&key).collect();
    let mut layout = PartitionLayout {
        top: Vec::new(),
        children: std::collections::HashMap::new(),
    };
    for item in items {
        match parent(&item).filter(|p| present.contains(p) && *p != key(&item)) {
            Some(p) => layout.children.entry(p).or_default().push(item),
            None => layout.top.push(item),
        }
    }
    layout
}

fn metadata_table_key(t: &sqlly_services::metadata::MetadataNode) -> TableKey {
    (t.schema.clone().unwrap_or_default(), t.name.clone())
}

/// The "Partitions" folder for a partitioned table's node, already holding
/// its partition nodes (so it shows its count without a load).
pub(crate) fn partitions_folder_node(
    table_node_id: &str,
    schema: &str,
    table: &str,
    depth: usize,
    children: Vec<TreeNode>,
) -> TreeNode {
    let mut folder = TreeNode::new(
        format!("{table_node_id}:partitions"),
        crate::localization::text("explorer.schema_tree.partitions_folder"),
        NodeKind::PartitionsFolder {
            schema: schema.to_string(),
            table: table.to_string(),
        },
        depth,
    );
    folder.children = children;
    folder.load_state = LoadState::Loaded;
    folder
}

/// The Tables folder's children from a server listing: partitions nested in
/// their parent's Partitions folder, everything else listed directly.
fn listed_table_nodes(
    folder_id: &str,
    tables: Vec<sqlly_services::metadata::MetadataNode>,
    depth: usize,
    schema_scoped: bool,
) -> Vec<TreeNode> {
    let mut layout = partition_layout(tables, metadata_table_key, |t| t.partition_of.clone());
    let top = std::mem::take(&mut layout.top);
    top.into_iter()
        .map(|t| listed_table_node(folder_id, t, depth, schema_scoped, &mut layout.children))
        .collect()
}

/// One lazily loaded table node. A partitioned table starts out holding just
/// its Partitions folder; its columns and other folders load on expand and
/// the folder is carried over ([`keep_partitions_folder`]).
fn listed_table_node(
    folder_id: &str,
    t: sqlly_services::metadata::MetadataNode,
    depth: usize,
    schema_scoped: bool,
    partitions: &mut std::collections::HashMap<
        TableKey,
        Vec<sqlly_services::metadata::MetadataNode>,
    >,
) -> TreeNode {
    let schema = t.schema.clone().unwrap_or_default();
    let name = t.name;
    let id = format!(
        "{folder_id}:t:{}:{}",
        escape_id_segment(&schema),
        escape_id_segment(&name)
    );
    let mut node = TreeNode::new(
        id.clone(),
        object_title(&schema, &name, schema_scoped),
        NodeKind::Table {
            schema: schema.clone(),
            name: name.clone(),
        },
        depth,
    );
    if let Some(parts) = partitions.remove(&(schema.clone(), name.clone())) {
        let folder_id = format!("{id}:partitions");
        let children = parts
            .into_iter()
            .map(|p| listed_table_node(&folder_id, p, depth + 2, schema_scoped, partitions))
            .collect();
        node.children = vec![partitions_folder_node(
            &id,
            &schema,
            &name,
            depth + 1,
            children,
        )];
    }
    node
}

/// A table node's freshly loaded children (columns and folders) never include
/// its Partitions folder, which came from the Tables listing; move the one the
/// node already had across so a load or refresh of the table keeps it.
pub(crate) fn keep_partitions_folder(previous: &mut Vec<TreeNode>, loaded: &mut Vec<TreeNode>) {
    if loaded
        .iter()
        .any(|c| matches!(c.kind, NodeKind::PartitionsFolder { .. }))
    {
        return;
    }
    if let Some(ix) = previous
        .iter()
        .position(|c| matches!(c.kind, NodeKind::PartitionsFolder { .. }))
    {
        loaded.push(previous.remove(ix));
    }
}

/// Display title for a schema object: bare name inside a schema folder,
/// `schema.name` in the flat display mode so every schema's objects are
/// distinguishable in the shared folder.
pub(crate) fn object_title(schema: &str, name: &str, schema_scoped: bool) -> String {
    if schema_scoped || schema.is_empty() {
        sanitize_display(name)
    } else {
        format!("{}.{}", sanitize_display(schema), sanitize_display(name))
    }
}

/// Make an identifier safe to *render*, without changing what it is.
///
/// `CREATE TABLE [My` + newline + `Table]` is legal SQL Server, and so are tabs
/// and other control characters. Painted raw into a fixed-height row, the label
/// wraps and the second line is clipped — so the table reads as "My" and its
/// real name is nowhere. In a tooltip the break reads as structure the name
/// doesn't have.
///
/// Only the display string is touched: node ids, the `NodeKind` schema/name that
/// generate SQL, and the qualified name in a tooltip all keep the true
/// identifier, so scripting and lookups are unaffected. A control character
/// becomes `·` rather than vanishing, because a name silently missing a
/// character is worse than one that shows it has something unusual in it.
pub(crate) fn sanitize_display(raw: &str) -> String {
    if !raw.chars().any(|c| c.is_control()) {
        return raw.to_string();
    }
    raw.chars()
        .map(|c| if c.is_control() { '\u{00B7}' } else { c })
        .collect()
}

/// Build a database node's children from an IntelliSense data-model snapshot,
/// mirroring the shapes (ids, titles, folder layout) the lazy loader produces
/// so a later server fetch of the same level is indistinguishable. Everything
/// the snapshot knows arrives `Loaded`; levels it cannot describe (Types,
/// Indexes, Statistics, Foreign Keys, procedure parameters when the snapshot
/// carries none) stay `Unloaded` and keep their lazy fetch.
pub(crate) fn build_hydrated_db_children(
    db_node_id: &str,
    db_depth: usize,
    snapshot: &sqlly_lang::sqlmodel::ModelSnapshot,
    schemas: &[String],
    prefs: crate::preferences::DataModelPreferences,
    db_type: DatabaseType,
) -> Vec<TreeNode> {
    let mut children =
        build_hydrated_db_children_inner(db_node_id, db_depth, snapshot, schemas, prefs, db_type);
    // The snapshot knows nothing about property graphs: the folder stays
    // unloaded and lazy, exactly as a live load builds it.
    if crate::graph::schema_tree::shows_graph_folder(db_type) {
        children.push(crate::graph::schema_tree::folder_node(
            db_node_id,
            db_depth + 1,
        ));
    }
    children
}

fn build_hydrated_db_children_inner(
    db_node_id: &str,
    db_depth: usize,
    snapshot: &sqlly_lang::sqlmodel::ModelSnapshot,
    schemas: &[String],
    prefs: crate::preferences::DataModelPreferences,
    db_type: DatabaseType,
) -> Vec<TreeNode> {
    use crate::preferences::{GeneralSchemaPlacement, SchemaDisplayMode, SystemSchemaPlacement};
    let child_depth = db_depth + 1;
    match schema_display(&prefs, db_type) {
        SchemaDisplayMode::FlatPrefixed => {
            let mut folders = object_folders_for_db(db_node_id, child_depth, db_type);
            for folder in &mut folders {
                fill_folder_from_snapshot(folder, snapshot, None, db_type);
            }
            folders
        }
        SchemaDisplayMode::SchemaFolders => {
            // Object counts per schema, for the empty-schema placement rules.
            // `schemas` is the full list (including empty ones); the snapshot
            // only knows schemas that contain objects.
            let mut counts: std::collections::HashMap<String, u64> =
                std::collections::HashMap::new();
            for entry in snapshot.objects() {
                let schema = entry
                    .reference
                    .namespace
                    .as_ref()
                    .map(|n| n.spelling().to_lowercase())
                    .unwrap_or_default();
                *counts.entry(schema).or_default() += 1;
            }
            let mut all: Vec<(String, u64)> = schemas
                .iter()
                .map(|s| {
                    (
                        s.clone(),
                        counts.get(&s.to_lowercase()).copied().unwrap_or(0),
                    )
                })
                .collect();
            all.sort_by(|a, b| cmp_object_names(("", &a.0), ("", &b.0)));

            let make_schema = |schema: String, depth: usize| {
                let mut node = TreeNode::new(
                    format!("{db_node_id}:sch:{}", escape_id_segment(&schema)),
                    schema.clone(),
                    NodeKind::SchemaFolder {
                        schema: schema.clone(),
                    },
                    depth,
                );
                let mut trio = object_folders_for_db(&node.id, depth + 1, db_type);
                for folder in &mut trio {
                    fill_folder_from_snapshot(folder, snapshot, Some(&schema), db_type);
                }
                node.children = trio;
                node.load_state = LoadState::Loaded;
                node
            };

            let (system, general): (Vec<_>, Vec<_>) = all
                .into_iter()
                .partition(|(name, _)| is_system_schema(name, db_type));

            let mut children: Vec<TreeNode> = Vec::new();
            let mut empty_general: Vec<TreeNode> = Vec::new();
            for (name, count) in general {
                match prefs.general_schemas {
                    GeneralSchemaPlacement::Show => {
                        children.push(make_schema(name, child_depth));
                    }
                    GeneralSchemaPlacement::ShowIfNotEmpty => {
                        if count > 0 {
                            children.push(make_schema(name, child_depth));
                        }
                    }
                    GeneralSchemaPlacement::ShowWithEmptyFolder => {
                        if count == 0 {
                            empty_general.push(make_schema(name, child_depth + 1));
                        } else {
                            children.push(make_schema(name, child_depth));
                        }
                    }
                }
            }
            if !empty_general.is_empty() {
                let mut folder = TreeNode::new(
                    format!("{db_node_id}:emptyschemas"),
                    crate::localization::text("explorer.schema_tree.empty_schemas_folder"),
                    NodeKind::EmptySchemasFolder,
                    child_depth,
                );
                folder.load_state = LoadState::Loaded;
                folder.children = empty_general;
                children.push(folder);
            }
            match prefs.system_schemas {
                SystemSchemaPlacement::Hidden => {}
                SystemSchemaPlacement::OnlyIfNotEmpty => {
                    for (name, count) in system {
                        if count > 0 {
                            children.push(make_schema(name, child_depth));
                        }
                    }
                }
                SystemSchemaPlacement::Folder => {
                    let system_children: Vec<TreeNode> = system
                        .into_iter()
                        .map(|(name, _)| make_schema(name, child_depth + 1))
                        .collect();
                    if !system_children.is_empty() {
                        let mut folder = TreeNode::new(
                            format!("{db_node_id}:sysschemas"),
                            crate::localization::text("explorer.schema_tree.system_schemas_folder"),
                            NodeKind::SystemSchemasFolder,
                            child_depth,
                        );
                        folder.load_state = LoadState::Loaded;
                        folder.children = system_children;
                        children.push(folder);
                    }
                }
            }
            children
        }
    }
}

/// A data-model routine marked as an Oracle package; it belongs in the
/// Packages folder, not with the procedures.
fn is_package_entry(entry: &sqlly_lang::sqlmodel::ObjectEntry) -> bool {
    entry.routine().is_some_and(|r| {
        r.language.as_deref() == Some(sqlly_intel::metadata::PACKAGE_ROUTINE_LANGUAGE)
    })
}

/// A data-model table marked as a SQL Server or Oracle external table; it belongs in
/// the External Tables folder, not Tables.
fn is_external_table_entry(entry: &sqlly_lang::sqlmodel::ObjectEntry) -> bool {
    matches!(
        &entry.body,
        sqlly_lang::sqlmodel::ObjectBody::Table(body)
            if body.options.contains_key(sqlly_intel::metadata::EXTERNAL_TABLE_OPTION)
    )
}

/// Fill one Tables/Views/Programmability folder with the snapshot's objects
/// (optionally scoped to one schema), marking the folder `Loaded`.
pub(crate) fn fill_folder_from_snapshot(
    folder: &mut TreeNode,
    snapshot: &sqlly_lang::sqlmodel::ModelSnapshot,
    schema_scope: Option<&str>,
    db_type: DatabaseType,
) {
    use sqlly_lang::sqlmodel::ObjectKind as MK;
    // The snapshot holds tables, views and routines only. Sequences,
    // packages, events, triggers and external tables stay unloaded so their
    // first expand lists them from the server instead of showing empty.
    if !matches!(
        folder.kind,
        NodeKind::TablesFolder
            | NodeKind::ViewsFolder
            | NodeKind::MaterializedViewsFolder
            | NodeKind::ProgrammabilityFolder
    ) {
        return;
    }
    // Oracle's snapshot carries no materialized views, so that folder lists
    // them from the server too.
    if db_type == DatabaseType::Oracle && matches!(folder.kind, NodeKind::MaterializedViewsFolder) {
        return;
    }
    let node_id = folder.id.clone();
    let child_depth = folder.depth + 1;
    // A Kusto database has no schemas, and neither has a model:
    // the row already stands under it.
    let scoped = schema_scope.is_some() || db_type.is_kql() || db_type.is_dax();
    let matviews_in_own_folder = db_type.is_kql()
        || db_type.supports_feature(DbFeature::MaterializedViews)
            && db_type != DatabaseType::CockroachDb;
    // The snapshot does not know Kusto's folders. Its names are enough for
    // the explorer's filter; the first expand still lists from the cluster.
    let filled = if db_type.is_kql() {
        LoadState::Unloaded
    } else {
        LoadState::Loaded
    };

    let mut entries: Vec<(
        String,
        String,
        &std::sync::Arc<sqlly_lang::sqlmodel::ObjectEntry>,
    )> = snapshot
        .objects()
        .filter(|e| match (&folder.kind, e.kind) {
            (NodeKind::TablesFolder, MK::Table) => !is_external_table_entry(e),
            (NodeKind::ViewsFolder, MK::View) => true,
            (NodeKind::ViewsFolder, MK::MaterializedView) => !matviews_in_own_folder,
            (NodeKind::MaterializedViewsFolder, MK::MaterializedView) => matviews_in_own_folder,
            (
                NodeKind::ProgrammabilityFolder,
                MK::Procedure
                | MK::Function
                | MK::ScalarFunction
                | MK::TableFunction
                | MK::AggregateFunction,
            ) => !is_package_entry(e),
            _ => false,
        })
        .map(|e| {
            let schema = e
                .reference
                .namespace
                .as_ref()
                .map(|n| n.spelling().to_string())
                .unwrap_or_default();
            let name = e.reference.name.spelling().to_string();
            (schema, name, e)
        })
        .filter(|(schema, _, _)| match schema_scope {
            Some(scope) => schema.eq_ignore_ascii_case(scope),
            None => true,
        })
        .collect();
    entries.sort_by(|a, b| cmp_object_names((&a.0, &a.1), (&b.0, &b.1)));

    let mut children: Vec<TreeNode> = Vec::new();
    // Programmability keeps its lazy Types folder ahead of the routine rows,
    // exactly like the server-loaded layout.
    if matches!(folder.kind, NodeKind::ProgrammabilityFolder) && !db_type.is_kql() {
        children.push(TreeNode::new(
            format!("{node_id}:types"),
            crate::localization::text("explorer.schema_tree.types_folder"),
            NodeKind::TypesFolder,
            child_depth,
        ));
    }
    if matches!(folder.kind, NodeKind::TablesFolder) {
        let mut layout = partition_layout(
            entries,
            |(schema, name, _)| (schema.clone(), name.clone()),
            |(_, _, entry)| {
                entry
                    .table()
                    .and_then(|t| t.partition_of())
                    .map(|(s, n)| (s.to_string(), n.to_string()))
            },
        );
        let top = std::mem::take(&mut layout.top);
        folder.children = top
            .into_iter()
            .map(|(schema, name, entry)| {
                hydrated_table_tree(
                    &node_id,
                    &schema,
                    &name,
                    entry,
                    child_depth,
                    scoped,
                    db_type,
                    &mut layout.children,
                )
            })
            .collect();
        folder.load_state = filled;
        return;
    }
    for (schema, name, entry) in entries {
        children.push(match &folder.kind {
            NodeKind::TablesFolder => hydrated_table_node_for_db(
                &node_id,
                &schema,
                &name,
                entry,
                child_depth,
                scoped,
                db_type,
            ),
            NodeKind::ViewsFolder => {
                hydrated_view_node(&node_id, &schema, &name, entry, child_depth, scoped)
            }
            NodeKind::MaterializedViewsFolder => hydrated_materialized_view_node(
                &node_id,
                &schema,
                &name,
                entry,
                child_depth,
                scoped,
            ),
            _ => hydrated_routine_node(&node_id, &schema, &name, entry, child_depth, scoped),
        });
    }
    folder.children = children;
    folder.load_state = filled;
}

/// Column node detail string in the lazy loader's format
/// (`"int, nullable"`, `"nvarchar(50), not null"`, `"int, identity, nullable"`),
/// so `parse_column_detail` and the scripting actions read hydrated columns
/// exactly like fetched ones.
pub(crate) fn hydrated_column_detail(col: &sqlly_lang::sqlmodel::ColumnDef) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(ty) = &col.ty {
        parts.push(ty.native.clone());
    }
    if col.identity {
        parts.push("identity".to_string());
    }
    parts.push(match col.nullable {
        Some(false) => "not null".to_string(),
        _ => "nullable".to_string(),
    });
    parts.join(", ")
}

pub(crate) fn hydrated_column_nodes(
    parent_id: &str,
    columns: &[sqlly_lang::sqlmodel::ColumnDef],
    depth: usize,
) -> Vec<TreeNode> {
    let mut cols: Vec<&sqlly_lang::sqlmodel::ColumnDef> = columns.iter().collect();
    cols.sort_by_key(|c| c.ordinal);
    cols.into_iter()
        .map(|c| {
            let name = c.name.spelling().to_string();
            let mut n = TreeNode::new(
                format!("{parent_id}:c:{}", escape_id_segment(&name)),
                name,
                NodeKind::Column,
                depth,
            );
            n.detail = Some(hydrated_column_detail(c));
            n
        })
        .collect()
}

/// One snapshot table awaiting placement: schema, name, entry.
type SnapshotTable<'a> = (
    String,
    String,
    &'a std::sync::Arc<sqlly_lang::sqlmodel::ObjectEntry>,
);

/// [`hydrated_table_node`] plus, for a partitioned table, its Partitions
/// folder holding the hydrated partitions (recursively).
#[allow(clippy::too_many_arguments)]
fn hydrated_table_tree(
    folder_id: &str,
    schema: &str,
    name: &str,
    entry: &std::sync::Arc<sqlly_lang::sqlmodel::ObjectEntry>,
    depth: usize,
    schema_scoped: bool,
    db_type: DatabaseType,
    partitions: &mut std::collections::HashMap<TableKey, Vec<SnapshotTable<'_>>>,
) -> TreeNode {
    let mut node = hydrated_table_node_for_db(
        folder_id,
        schema,
        name,
        entry,
        depth,
        schema_scoped,
        db_type,
    );
    if let Some(parts) = partitions.remove(&(schema.to_string(), name.to_string())) {
        let partitions_id = format!("{}:partitions", node.id);
        let children = parts
            .into_iter()
            .map(|(s, n, e)| {
                hydrated_table_tree(
                    &partitions_id,
                    &s,
                    &n,
                    e,
                    depth + 2,
                    schema_scoped,
                    db_type,
                    partitions,
                )
            })
            .collect();
        node.children.push(partitions_folder_node(
            &node.id,
            schema,
            name,
            depth + 1,
            children,
        ));
    }
    node
}

pub(crate) fn hydrated_table_node_for_db(
    folder_id: &str,
    schema: &str,
    name: &str,
    entry: &sqlly_lang::sqlmodel::ObjectEntry,
    depth: usize,
    schema_scoped: bool,
    db_type: DatabaseType,
) -> TreeNode {
    let id = format!(
        "{folder_id}:t:{}:{}",
        escape_id_segment(schema),
        escape_id_segment(name)
    );
    let mut node = TreeNode::new(
        id.clone(),
        object_title(schema, name, schema_scoped),
        NodeKind::Table {
            schema: schema.to_string(),
            name: name.to_string(),
        },
        depth,
    );
    if let Some(body) = entry.table() {
        let mut children = hydrated_column_nodes(&id, &body.columns, depth + 1);
        if db_type.is_kql() || db_type.is_dax() {
            node.children = children;
            node.load_state = LoadState::Loaded;
            return node;
        }
        children.push(TreeNode::new(
            format!("{id}:indexes"),
            crate::localization::text("explorer.schema_tree.indexes_folder"),
            NodeKind::IndexesFolder {
                schema: schema.to_string(),
                table: name.to_string(),
            },
            depth + 1,
        ));
        if db_type != DatabaseType::ClickHouse {
            children.push(TreeNode::new(
                format!("{id}:statistics"),
                crate::localization::text("explorer.schema_tree.statistics_folder"),
                NodeKind::StatisticsFolder {
                    schema: schema.to_string(),
                    table: name.to_string(),
                },
                depth + 1,
            ));
            children.push(TreeNode::new(
                format!("{id}:foreignkeys"),
                crate::localization::text("explorer.schema_tree.foreign_keys_folder"),
                NodeKind::ForeignKeysFolder {
                    schema: schema.to_string(),
                    table: name.to_string(),
                },
                depth + 1,
            ));
            children.push(TreeNode::new(
                format!("{id}:triggers"),
                crate::localization::text("explorer.schema_tree.table_triggers_folder"),
                NodeKind::TriggersFolder {
                    schema: schema.to_string(),
                    table: name.to_string(),
                },
                depth + 1,
            ));
        }
        children.push(TreeNode::new(
            format!("{id}:constraints"),
            crate::localization::text("explorer.schema_tree.constraints_folder"),
            NodeKind::ConstraintsFolder {
                schema: schema.to_string(),
                table: name.to_string(),
            },
            depth + 1,
        ));
        node.children = children;
        node.load_state = LoadState::Loaded;
    }
    node
}

pub(crate) fn hydrated_view_node(
    folder_id: &str,
    schema: &str,
    name: &str,
    entry: &sqlly_lang::sqlmodel::ObjectEntry,
    depth: usize,
    schema_scoped: bool,
) -> TreeNode {
    let id = format!(
        "{folder_id}:v:{}:{}",
        escape_id_segment(schema),
        escape_id_segment(name)
    );
    let mut node = TreeNode::new(
        id.clone(),
        object_title(schema, name, schema_scoped),
        NodeKind::View {
            schema: schema.to_string(),
            name: name.to_string(),
        },
        depth,
    );
    if let sqlly_lang::sqlmodel::ObjectBody::View(body) = &entry.body {
        node.children = hydrated_column_nodes(&id, &body.columns, depth + 1);
        node.load_state = LoadState::Loaded;
    }
    node
}

pub(crate) fn hydrated_materialized_view_node(
    folder_id: &str,
    schema: &str,
    name: &str,
    entry: &sqlly_lang::sqlmodel::ObjectEntry,
    depth: usize,
    schema_scoped: bool,
) -> TreeNode {
    let id = format!(
        "{folder_id}:mv:{}:{}",
        escape_id_segment(schema),
        escape_id_segment(name)
    );
    let mut node = TreeNode::new(
        id.clone(),
        object_title(schema, name, schema_scoped),
        NodeKind::MaterializedView {
            schema: schema.to_string(),
            name: name.to_string(),
        },
        depth,
    );
    if let sqlly_lang::sqlmodel::ObjectBody::View(body) = &entry.body {
        node.children = hydrated_column_nodes(&id, &body.columns, depth + 1);
        node.load_state = LoadState::Loaded;
    }
    node
}

pub(crate) fn hydrated_routine_node(
    folder_id: &str,
    schema: &str,
    name: &str,
    entry: &sqlly_lang::sqlmodel::ObjectEntry,
    depth: usize,
    schema_scoped: bool,
) -> TreeNode {
    let is_function = matches!(
        entry.kind,
        sqlly_lang::sqlmodel::ObjectKind::Function
            | sqlly_lang::sqlmodel::ObjectKind::ScalarFunction
            | sqlly_lang::sqlmodel::ObjectKind::TableFunction
            | sqlly_lang::sqlmodel::ObjectKind::AggregateFunction
    );
    let prefix = if is_function { "f" } else { "p" };
    let id = format!(
        "{folder_id}:{prefix}:{}:{}",
        escape_id_segment(schema),
        escape_id_segment(name)
    );
    let kind = if is_function {
        NodeKind::Function {
            schema: schema.to_string(),
            name: name.to_string(),
        }
    } else {
        NodeKind::Procedure {
            schema: schema.to_string(),
            name: name.to_string(),
        }
    };
    let mut node = TreeNode::new(
        id.clone(),
        object_title(schema, name, schema_scoped),
        kind,
        depth,
    );
    // Parameters are lazy in the GPUI snapshot (load_parameters=false), so
    // routines usually stay Unloaded and fetch on expand. When the snapshot
    // does carry parameters (e.g. enriched by a previous expansion and then
    // persisted), hydrate them too.
    if let Some(body) = entry.routine()
        && !body.params.is_empty()
    {
        node.children = body
            .params
            .iter()
            .map(|p| {
                let pname = p.name.spelling().to_string();
                let data_type = p.ty.as_ref().map(|t| t.native.clone()).unwrap_or_default();
                let is_output = matches!(
                    p.mode,
                    sqlly_lang::sqlmodel::ParamMode::Out | sqlly_lang::sqlmodel::ParamMode::InOut
                );
                let mut n = TreeNode::new(
                    format!("{id}:param:{}", escape_id_segment(&pname)),
                    pname,
                    NodeKind::Parameter {
                        data_type: data_type.clone(),
                        is_output,
                    },
                    depth + 1,
                );
                n.detail = Some(if is_output {
                    format!("{data_type} OUTPUT")
                } else {
                    data_type
                });
                n
            })
            .collect();
        node.load_state = LoadState::Loaded;
    }
    node
}

/// Merge a hydrated child set into an existing node. An `Unloaded` node adopts
/// the hydrated children wholesale and becomes `Loaded`; a node the server (or
/// an earlier hydration) already populated keeps its own children, and the
/// merge recurses into matching ids so deeper `Unloaded` levels still fill.
/// `Loading` nodes recurse too — the in-flight fetch owns the node and will
/// overwrite it, but its already-present children can still gain depth.
pub(crate) fn merge_hydrated_children(existing: &mut TreeNode, hydrated: Vec<TreeNode>) {
    if matches!(existing.load_state, LoadState::Unloaded) {
        if !hydrated.is_empty() {
            existing.children = hydrated;
            existing.load_state = LoadState::Loaded;
        }
        return;
    }
    for h in hydrated {
        if let Some(e) = existing.children.iter_mut().find(|c| c.id == h.id) {
            // A level built unloaded on purpose stays so, with new children.
            if matches!(h.load_state, LoadState::Unloaded) && !h.children.is_empty() {
                if matches!(e.load_state, LoadState::Unloaded) {
                    e.children = h.children;
                }
                continue;
            }
            merge_hydrated_children(e, h.children);
        }
    }
}

/// If `parent` is a table/view and `children` are column nodes, return the
/// `(schema, name, column_names)` triple so the parent view can enrich the
/// live completion catalog (incremental column completion). Returns `None` for
/// non-table/view nodes.
pub(crate) fn column_load_payload(
    parent: &NodeKind,
    children: &[TreeNode],
) -> Option<(String, String, Vec<String>)> {
    let (schema, name) = match parent {
        NodeKind::Table { schema, name } => (schema.clone(), name.clone()),
        NodeKind::View { schema, name } => (schema.clone(), name.clone()),
        _ => return None,
    };
    let columns: Vec<String> = children
        .iter()
        .filter(|c| matches!(c.kind, NodeKind::Column))
        .map(|c| c.title.clone())
        .collect();
    Some((schema, name, columns))
}

/// If `parent` is a procedure/function and `children` are parameter nodes,
/// return the `(schema, name, parameters)` triple so the parent view can enrich
/// the live completion procedures (EXEC snippets with real parameter slots).
/// Returns `None` for non-procedure/function nodes.
pub(crate) fn parameter_load_payload(
    parent: &NodeKind,
    children: &[TreeNode],
) -> Option<(String, String, Vec<ProcedureParameter>)> {
    let (schema, name) = match parent {
        NodeKind::Procedure { schema, name } => (schema.clone(), name.clone()),
        NodeKind::Function { schema, name } => (schema.clone(), name.clone()),
        _ => return None,
    };
    let parameters: Vec<ProcedureParameter> = children
        .iter()
        .filter_map(|c| match &c.kind {
            NodeKind::Parameter {
                data_type,
                is_output,
            } => {
                let mut p = ProcedureParameter::new(c.title.clone(), data_type.clone());
                if *is_output {
                    p = p.output();
                }
                Some(p)
            }
            _ => None,
        })
        .collect();
    Some((schema, name, parameters))
}

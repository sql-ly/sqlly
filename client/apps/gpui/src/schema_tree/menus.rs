use gpui::{Context, Entity, Window};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::maintenance::{MaintenanceOp, MaintenanceScope, MaintenanceText, ops_for};
use sqlly_services::tool_dialects::maintenance_dialect;
use uuid::Uuid;

use super::model::NodeKind;
use super::model::TreeNode;
use super::{
    ExplorerActionContext, SchemaTree, SchemaTreeEvent, ScriptDestination, TableSaveFormat,
    TableScriptKind, script_object_kind,
};
use crate::model_codegen::ModelLanguage;

/// Typed context-menu action for the schema tree explorer.
#[derive(Clone, Debug, PartialEq)]
pub enum ExplorerMenuAction {
    NewQuery,
    Connect,
    /// Close this node's server connection and return it to the default
    /// (gray) state. Per node — other connected servers are untouched.
    Disconnect,
    ConnectToCurrentQuery,
    OpenInNewTab,
    Refresh,
    AddServer,
    #[allow(dead_code)]
    ManageConnections,
    EditConnection,
    /// Open the connection editor on an independent copy of this saved
    /// connection; nothing is written until the copy is saved.
    DuplicateConnection,
    DeleteConnection,
    Properties,
    /// Launch the engine's native CLI (psql, mysql, sqlcmd, redis-cli, …) in
    /// a terminal window with this connection's settings applied.
    OpenInTerminal,

    SelectTopRows {
        limit: usize,
    },
    DesignQuery,
    /// Open a new Diagram Studio tab (populated from this database/schema/table
    /// when connected).
    NewDiagramStudio,
    /// Open the view's definition in the visual view designer.
    DesignView,
    /// Start a new view in the visual view designer (Views folder).
    NewView,
    CreateTo {
        destination: ScriptDestination,
    },
    SaveDataAs {
        format: TableSaveFormat,
    },
    TransferDataTo,
    ScriptInsert,
    ScriptMerge,
    DeleteAllRows,
    TruncateTable,
    DropTable,

    // Tier 2: Common RDBMS features
    ViewData,
    FilterData,
    CountRows,
    ScriptAlter,
    EditStructure,
    ScriptDrop,
    Rename,
    EditDefinition,
    ViewDependencies,
    FindUsages,
    /// Reports on the open report server that use this object.
    #[cfg(not(target_arch = "wasm32"))]
    FindReports,

    RunProcedure,
    CopyInvocation,

    CopyName,
    CopyQualifiedName,

    // Tier 3: SQLLY differentiators
    AskSchema,
    GenerateSql,
    FindJoinPath,
    PinToContext,
    FocusInRelationships,
    /// Open the Graph Database Studio sampling this table.
    ExploreInGraphStudio,
    /// Open the read-only Extent X-ray tab for a Kusto table.
    ExtentXray,
    /// Rename a column in the database, open tabs and files.
    #[cfg(not(target_arch = "wasm32"))]
    RenameEverywhere,
    /// Put a Kusto table or function name into the query at the caret.
    InsertKqlReference,
    /// Put an empty Kusto `datatable` with this table's columns there.
    InsertKqlDatatable,
    /// Open Kusto Studio on this object or database.
    KustoStudio(super::kusto::KustoStudioPage),
    /// The first rows of a Kusto external table or materialized view.
    KustoRows,
    /// Open the Model Explorer on a semantic model.
    ModelExplorer,

    /// Export the whole database as a SQL dump file.
    ExportDatabaseSql,
    /// Batch-export every table of this database/schema to files.
    ExportTables,
    /// Open the import wizard with clipboard text, targeting this database.
    ImportFromClipboard,
    /// Stream a .sql script file against this database connection.
    RunSqlFile,
    /// Open the Object Browser inventory for this database or schema.
    BrowseObjects,
    /// Search every table in this database for a literal value.
    SearchDatabaseValue,
    /// Capture this database's schema as a saved snapshot.
    SaveSchemaSnapshot,
    /// Open the snapshot timeline for this database.
    SchemaHistory,

    /// Hide this schema from the explorer on this connection (remembered
    /// with the connection; queries and IntelliSense still see it).
    HideSchema,
    /// Bring back every schema hidden from the explorer in this database.
    ShowHiddenSchemas,

    /// Open the Create Database dialog for this server.
    CreateDatabase,
    /// Open the Drop Database dialog for this database.
    DropDatabase,
    /// Open the Rename Database dialog (PostgreSQL, SQL Server).
    RenameDatabase,

    // Document stores
    /// Read a collection's or table's first documents in a new tab.
    StoreBrowse,
    /// Open the Documents page. The browser build has none.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    StoreDocuments,

    // Redis key browser
    /// Open the key view: header strip, paged value, per-type edits.
    RedisOpenValue,
    /// Open a tab that reads the key with the command its type calls for
    /// (the pre-key-view behaviour, kept for a plain query result).
    RedisOpenInQueryTab,
    /// Copy that read command (or the folder's SCAN) to the clipboard.
    RedisCopyCommand,
    /// Set the key's time to live (EXPIRE) after a prompt.
    RedisSetTtl,
    /// Remove the key's time to live (PERSIST).
    RedisPersist,
    /// Delete the key (DEL) after confirmation.
    RedisDeleteKey,
    /// Prompt for the MATCH pattern the database node scans with.
    RedisFilterKeys,
    /// Open a tab that lists the database's keys in a sortable table with
    /// their encoding, element count, memory and expiry time.
    RedisKeyTable,
    /// Scan every key again.
    RedisClearFilter,
    /// Materialize the next window of rows the listing already scanned (no
    /// rescan): the note row's click, offered on the note's menu too.
    RedisLoadMore,
    /// Continue the listing's SCAN from the cursor it stopped at, appending
    /// what it finds to the rows already shown.
    RedisScanMore,
    /// Open the memory analyzer report pane for this database (read-only
    /// bounded reports beside Disk Usage: memory by type, top keys, TTL
    /// distribution).
    RedisMemoryAnalyzer,
    /// Open the Redis Cluster topology pane for this connection.
    RedisClusterTopology,
    /// Open the Job Queues tab on this connection.
    RedisQueues,
    /// Open ClickHouse Health Doctor for this server or database.
    ClickHouseHealthDoctor,
    /// Open ClickHouse Storage Studio for this server, database, or table.
    ClickHouseStorageStudio,
    /// BigQuery: run a zero-cost `tabledata.list` preview of the top 100 rows.
    WarehouseFreePreviewRows,
    /// Cloud warehouses (Snowflake, BigQuery, Databricks): script a Time Travel query.
    WarehouseTimeTravelQuery,
    /// Snowflake / BigQuery: script a Zero-Copy Clone DDL statement.
    WarehouseZeroCopyClone,
    /// Snowflake: script `UNDROP TABLE` recovery.
    WarehouseSnowflakeUndropTable,
    /// Databricks: script `DESCRIBE HISTORY` for a Delta Lake table.
    WarehouseDeltaHistory,
    /// Databricks: script `DESCRIBE DETAIL` for a Delta Lake table.
    WarehouseDeltaDetail,
    /// Databricks: script `OPTIMIZE` Delta Lake compaction.
    WarehouseDatabricksOptimizeTable,
    /// Databricks: script `RESTORE TABLE ... TO VERSION AS OF` recovery.
    WarehouseDatabricksRestoreTable,
    /// Amazon Redshift: query `svv_table_info` for storage & vacuum health.
    WarehouseRedshiftTableHealth,
    /// Amazon Redshift: script `VACUUM` + `ANALYZE` for a table.
    WarehouseRedshiftVacuumAnalyze,
    /// Amazon Redshift: script reviewed `COPY ... FROM 's3://...'` template.
    WarehouseRedshiftCopyFromS3,
    /// Amazon Redshift: script reviewed `UNLOAD (...) TO 's3://...'` template.
    WarehouseRedshiftUnloadToS3,
    /// Open Oracle Enterprise Studio for this Oracle server or database.
    OracleEnterpriseStudio,
    /// Oracle: open an `ALTER … COMPILE` script for a package, procedure,
    /// function, trigger or view.
    OracleCompile(crate::oracle_scripts::CompileTarget),
    /// Delete every key matching this folder's prefix (or a database's
    /// pattern) after a dry-run count, in confirmed UNLINK batches.
    RedisBulkDelete,
    /// Set or remove the TTL on every key matching this folder's prefix (or
    /// a database's pattern) after a dry-run count.
    RedisBulkTtl,
    /// Run a local redis-cli command file against this database, line-wise
    /// with per-line error capture.
    RedisImportCommands,
    /// Rename the key (RENAMENX, or RENAME to overwrite) after a review.
    RedisRenameKey,
    /// Copy the key to another logical database (COPY … DB n).
    RedisCopyToDatabase,
    /// Copy the key to another connection (DUMP here, RESTORE there).
    RedisCopyToConnection,
    /// Export the folder's (or database's) keys as an importable command
    /// file (SQLLY.DUMPSCRIPT).
    RedisExportCommands,
    /// Name the logical database on this profile (`db3 — sessions`).
    RedisNameDatabase,
    /// Choose which logical databases the explorer lists for the profile.
    RedisVisibleDatabases,
    /// Open a tab that runs `FT.INFO` on the search index.
    RedisIndexInfo,
    /// Open a tab seeded with a match-everything `FT.SEARCH` over the index.
    RedisIndexQuery,
    /// Open a tab seeded with `FT.EXPLAIN` for the index.
    RedisIndexExplain,
    /// Open a tab seeded with `FT.PROFILE` for the index.
    RedisIndexProfile,
    /// Open a reviewed `FT.DROPINDEX` script for the index (destructive:
    /// running it confirms first).
    RedisIndexDrop,
    /// FalkorDB: run a sample of the graph (or of the label / relationship
    /// type) in a new tab, drawn by the graph result view.
    RedisGraphOpen,
    /// FalkorDB: open a `GRAPH.EXPLAIN` script for the graph.
    RedisGraphExplain,
    /// FalkorDB: open a `GRAPH.PROFILE` script for the graph.
    RedisGraphProfile,
    /// FalkorDB: run the graph's statistics (labels, types, degrees, hubs,
    /// orphans) in a new tab.
    RedisGraphStats,
    /// FalkorDB: open a reviewed `GRAPH.DELETE` script (destructive:
    /// running it confirms first).
    RedisGraphDelete,

    /// Script as CREATE for explorer leaf objects (triggers, constraints, etc.).
    ScriptCreate,
    /// Open a preview tab to install a PostgreSQL extension.
    InstallExtension,
    /// Open an ALTER EVENT preview for a MySQL/MariaDB event.
    EditEvent,
    /// Open a REFRESH MATERIALIZED VIEW preview.
    RefreshMaterializedView,

    /// Generate a typed data model (TypeScript interface, Prisma model, Go
    /// struct, …) from the table/view's live column metadata, into a new tab
    /// or the clipboard.
    GenerateModel {
        language: ModelLanguage,
        destination: ScriptDestination,
    },
    /// Generate one file of models for every table in the schema/database.
    GenerateModelsForAll {
        language: ModelLanguage,
    },

    ToggleFavorite,
    Unpin,
    MovePinnedUp,
    MovePinnedDown,
    /// Pin the object (if it is not pinned yet) into a named pin group, or
    /// into the ungrouped default when `group` is `None`.
    PinToGroup {
        group: Option<uuid::Uuid>,
    },
    /// Ask for a name, create a pin group on this server, and put the
    /// object in it.
    NewPinGroup,
    /// Rename the right-clicked pin group folder.
    RenamePinGroup,
    /// Delete the right-clicked pin group; its objects stay pinned.
    DeletePinGroup,

    /// Open one of the tool dialogs against the node that was right-clicked.
    /// These live in the server and database Tools submenus; the app retargets
    /// the connection to that node before opening the tool.
    Tool(ExplorerTool),

    /// One entry of the Maintenance submenu on a database, table, or index
    /// node: vacuum / analyze / reindex / update statistics / integrity check
    /// in the node's engine vocabulary. `Script` opens the statement in a new
    /// query tab bound to the node; `Run` confirms first, then executes it
    /// through the normal query path.
    Maintenance {
        op: MaintenanceOp,
        mode: MaintenanceMode,
    },

    /// Run a user template flagged as an explorer action against this object.
    /// The name re-resolves the template at dispatch time, so edits between
    /// menu build and click can't fire a stale body.
    RunTemplate {
        name: String,
    },

    /// Collect this object into the active Deploy Cart, optionally with its
    /// table data (tables only carry data).
    AddToDeployCart {
        include_data: bool,
    },
    /// Open the Deploy Cart window.
    OpenDeployCart,

    /// A property graph action (`crate::graph::schema_tree::GraphAction`),
    /// routed to `AppView`.
    Graph(crate::graph::schema_tree::GraphAction),
    /// A Lance table or reference action, routed to `AppView`.
    Lance(super::lance_menu::LanceMenuAction),

    /// A multi-selection action: acts on every selected object.
    Bulk(super::BulkTreeAction),
}

/// Script-first (review in a tab) or run-now (confirm, then execute) form of
/// a Maintenance submenu entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaintenanceMode {
    Script,
    Run,
}

/// The scope a node's Maintenance submenu addresses, from its kind. `None`
/// for kinds that carry no maintenance menu.
pub fn maintenance_scope(kind: &NodeKind) -> Option<MaintenanceScope> {
    match kind {
        NodeKind::Database(_) => Some(MaintenanceScope::Database),
        NodeKind::Table { .. } => Some(MaintenanceScope::Table),
        NodeKind::Index { .. } => Some(MaintenanceScope::Index),
        _ => None,
    }
}

/// The Maintenance submenu for a scope, built from the node's engine: each
/// offered op appears twice — its Script form, then (after a separator) its
/// Run form. An engine without a maintenance vocabulary gets a single
/// disabled entry carrying the capability reason instead of items that would
/// fail; every entry needs a connection to run against.
fn maintenance_submenu(scope: MaintenanceScope, availability: &MenuAvailability) -> MenuEntry {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    let entries = match crate::capabilities::maintenance(availability.db) {
        unavailable @ crate::capabilities::Capability::Unavailable(_) => vec![M::ActionOwned {
            label: unavailable.reason().unwrap_or_default(),
            action: A::Refresh,
            enabled: false,
        }],
        crate::capabilities::Capability::Available => {
            let Some(dialect) = maintenance_dialect(availability.db) else {
                return M::SubmenuOwned {
                    label: crate::localization::text("explorer.menus.maintenance_group"),
                    entries: Vec::new(),
                    enabled: false,
                };
            };
            let ops: Vec<(MaintenanceOp, MaintenanceText)> = ops_for(dialect, scope)
                .into_iter()
                .filter_map(|op| op.describe(dialect, scope).map(|text| (op, text)))
                .collect();
            let mut entries: Vec<MenuEntry> = ops
                .iter()
                .map(|(op, text)| M::Action {
                    label: text.script_label,
                    action: A::Maintenance {
                        op: *op,
                        mode: MaintenanceMode::Script,
                    },
                    enabled: availability.has_connection,
                })
                .collect();
            entries.push(M::Separator);
            entries.extend(ops.iter().map(|(op, text)| M::Action {
                label: text.run_label,
                action: A::Maintenance {
                    op: *op,
                    mode: MaintenanceMode::Run,
                },
                // Running is a write: a SELECT-only connection scripts only.
                enabled: availability.has_connection && availability.can_mutate,
            }));
            entries
        }
    };
    let has_items = entries.iter().any(|e| {
        matches!(
            e,
            M::Action { .. } | M::ActionOwned { .. } | M::SubmenuOwned { .. }
        )
    });
    M::SubmenuOwned {
        label: crate::localization::text("explorer.menus.maintenance_group"),
        entries,
        enabled: has_items,
    }
}

/// A tool dialog reachable from a server or database node's Tools submenu.
///
/// These used to sit in the application Tools menu, where they always opened
/// against whatever connection happened to be active. Hanging them off the
/// node instead makes the target explicit: the server or database you
/// right-clicked is the one the tool opens on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplorerTool {
    ServerDashboard,
    SqlAgent,
    Security,
    SecuritySimulator,
    #[cfg(not(target_arch = "wasm32"))]
    AccessReview,
    ConnectionHealth,
    BackupRestore,
    ActivityMonitor,
    Designers,
    ImportExport,
    SchemaCompare,
    #[cfg(not(target_arch = "wasm32"))]
    Dacpac,
    DataCompare,
    #[cfg(not(target_arch = "wasm32"))]
    DataTransfer,
    #[cfg(not(target_arch = "wasm32"))]
    MaskedCopy,
    #[cfg(not(target_arch = "wasm32"))]
    MigrationCheck,
    QueryInsights,
    DiskUsage,
    IndexAnalyzer,
    TestDataGenerator,
    RelationshipGraph,
    GraphStudio,
    QueryBuilder,
    DocumentSchema,
    TenantScoping,
    QueryHistory,
    ExtendedEvents,
    QueryProfiler,
    CentralManagementServers,
    /// The Activity Monitor's Redis Profiler (MONITOR) tab.
    RedisProfiler,
    /// The Activity Monitor's Redis Pub/Sub tab.
    RedisPubSub,
}

impl ExplorerTool {
    /// Menu label, matching the wording these tools carried in the application
    /// Tools menu.
    pub fn label(self) -> String {
        crate::localization::text(match self {
            Self::ServerDashboard => "explorer.menus.tool_server_dashboard",
            Self::SqlAgent => "explorer.menus.tool_sql_agent",
            Self::Security => "explorer.menus.tool_security",
            Self::SecuritySimulator => "explorer.menus.tool_security_simulator",
            #[cfg(not(target_arch = "wasm32"))]
            Self::AccessReview => "explorer.menus.tool_access_review",
            Self::ConnectionHealth => "explorer.menus.tool_connection_health",
            Self::BackupRestore => "explorer.menus.tool_backup_restore",
            Self::ActivityMonitor => "explorer.menus.tool_activity_monitor",
            Self::Designers => "explorer.menus.tool_designers",
            Self::ImportExport => "explorer.menus.tool_import_export",
            Self::SchemaCompare => "explorer.menus.tool_schema_compare",
            #[cfg(not(target_arch = "wasm32"))]
            Self::Dacpac => "explorer.menus.tool_dacpac",
            Self::DataCompare => "explorer.menus.tool_data_compare",
            #[cfg(not(target_arch = "wasm32"))]
            Self::DataTransfer => "explorer.menus.tool_data_transfer",
            #[cfg(not(target_arch = "wasm32"))]
            Self::MaskedCopy => "explorer.menus.tool_masked_copy",
            #[cfg(not(target_arch = "wasm32"))]
            Self::MigrationCheck => "explorer.menus.tool_migration_check",
            Self::QueryInsights => "explorer.menus.tool_query_insights",
            Self::DiskUsage => "explorer.menus.tool_disk_usage",
            Self::IndexAnalyzer => "explorer.menus.tool_index_analyzer",
            Self::TestDataGenerator => "explorer.menus.tool_test_data_generator",
            Self::RelationshipGraph => "explorer.menus.tool_relationship_graph",
            Self::GraphStudio => "graph.studio.menu.tool_label",
            Self::QueryBuilder => "explorer.menus.tool_query_builder",
            Self::DocumentSchema => "explorer.menus.tool_document_schema",
            Self::TenantScoping => "explorer.menus.tool_tenant_scoping",
            Self::QueryHistory => "explorer.menus.tool_query_history",
            Self::ExtendedEvents => "explorer.menus.tool_extended_events",
            Self::QueryProfiler => "explorer.menus.tool_query_profiler",
            Self::CentralManagementServers => "explorer.menus.tool_central_management",
            Self::RedisProfiler => "explorer.menus.tool_redis_profiler",
            Self::RedisPubSub => "explorer.menus.tool_redis_pubsub",
        })
    }
}

/// The tools a server node offers: instance-wide surfaces.
pub const SERVER_TOOLS: &[ExplorerTool] = &[
    ExplorerTool::ServerDashboard,
    ExplorerTool::SqlAgent,
    ExplorerTool::Security,
    ExplorerTool::SecuritySimulator,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::AccessReview,
    ExplorerTool::ConnectionHealth,
    // Server-scoped Disk Usage lists every database; the database-node entry
    // (in `DATABASE_TOOLS`) scopes to a single database.
    ExplorerTool::DiskUsage,
];

/// [`SERVER_TOOLS`] plus the tools only SQL Server has. DACPAC is here
/// because it can create a database on the server.
pub const SQL_SERVER_TOOLS: &[ExplorerTool] = &[
    ExplorerTool::ServerDashboard,
    ExplorerTool::QueryProfiler,
    ExplorerTool::SqlAgent,
    ExplorerTool::Security,
    ExplorerTool::SecuritySimulator,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::AccessReview,
    ExplorerTool::ConnectionHealth,
    ExplorerTool::DiskUsage,
    ExplorerTool::CentralManagementServers,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::Dacpac,
];

fn is_oracle(availability: &MenuAvailability) -> bool {
    availability.db.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::OracleNet
}

/// The Script as COMPILE entry, on Oracle only.
fn oracle_compile(key: &'static str, availability: &MenuAvailability) -> Option<MenuEntry> {
    is_oracle(availability).then(|| {
        localized_action(
            key,
            ExplorerMenuAction::OracleCompile(crate::oracle_scripts::CompileTarget::Object),
            availability.can_mutate,
        )
    })
}

fn is_sql_server(availability: &MenuAvailability) -> bool {
    availability.db.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::Tds
}

/// The tools a database node offers. Security appears here as well as on the
/// server: users and roles are database-scoped too. The database menu sorts
/// them into its Data, Schema and Tools groups; a test checks it still offers
/// each of these exactly once.
#[cfg(test)]
pub const DATABASE_TOOLS: &[ExplorerTool] = &[
    ExplorerTool::Security,
    ExplorerTool::SecuritySimulator,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::AccessReview,
    ExplorerTool::BackupRestore,
    ExplorerTool::ActivityMonitor,
    ExplorerTool::Designers,
    ExplorerTool::ImportExport,
    ExplorerTool::SchemaCompare,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::Dacpac,
    ExplorerTool::DataCompare,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::DataTransfer,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::MaskedCopy,
    #[cfg(not(target_arch = "wasm32"))]
    ExplorerTool::MigrationCheck,
    ExplorerTool::QueryInsights,
    ExplorerTool::DiskUsage,
    ExplorerTool::IndexAnalyzer,
    ExplorerTool::TestDataGenerator,
    ExplorerTool::RelationshipGraph,
    ExplorerTool::GraphStudio,
    ExplorerTool::QueryBuilder,
    ExplorerTool::DocumentSchema,
    ExplorerTool::TenantScoping,
    ExplorerTool::QueryHistory,
    ExplorerTool::QueryProfiler,
    ExplorerTool::ExtendedEvents,
];

/// The tools a Redis database offers: the monitoring surfaces its `INFO`,
/// `CLIENT LIST`, `SLOWLOG` and keyspace memory sample feed.
pub const REDIS_DATABASE_TOOLS: &[ExplorerTool] = &[
    ExplorerTool::ServerDashboard,
    ExplorerTool::ActivityMonitor,
    ExplorerTool::QueryInsights,
    ExplorerTool::DiskUsage,
    ExplorerTool::QueryHistory,
    // The ACL page (ACL users and log).
    ExplorerTool::Security,
    // FalkorDB graphs; the Studio probes for the module when it opens.
    ExplorerTool::GraphStudio,
    ExplorerTool::SecuritySimulator,
];

/// Context menus of the Redis key browser (everything under a Redis server
/// node). Databases scan and filter, folders copy their SCAN, keys open,
/// copy, expire and delete.
pub(crate) fn redis_menu_entries(
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;
    let action = |key, action, enabled| M::ActionOwned {
        label: crate::localization::text(key),
        action,
        enabled,
    };
    let mut entries = copy_name_only_entries();
    match &ctx.kind {
        NodeKind::Database(_) => {
            // New Query leads here too, as on every database menu; Copy Name
            // moves to the footer.
            entries.clear();
            let mut tools = vec![
                action(
                    "explorer.menus.redis_database_memory_analyzer",
                    A::RedisMemoryAnalyzer,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_cluster_topology",
                    A::RedisClusterTopology,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_profiler",
                    A::Tool(ExplorerTool::RedisProfiler),
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_pubsub",
                    A::Tool(ExplorerTool::RedisPubSub),
                    availability.has_connection,
                ),
                M::Separator,
            ];
            // The workbench tabs are not part of the browser build.
            #[cfg(not(target_arch = "wasm32"))]
            if crate::workbench::Surface::Queues.is_released() {
                tools.insert(
                    2,
                    action(
                        "explorer.menus.redis_database_queues",
                        A::RedisQueues,
                        availability.has_connection,
                    ),
                );
            }
            tools.extend(tool_items(REDIS_DATABASE_TOOLS, availability));
            entries.extend([
                action(
                    "explorer.menus.redis_database_new_query",
                    A::NewQuery,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_key_table",
                    A::RedisKeyTable,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_filter_keys",
                    A::RedisFilterKeys,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_clear_filter",
                    A::RedisClearFilter,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_database_scan_more",
                    A::RedisScanMore,
                    availability.has_connection && availability.redis_scan_more,
                ),
                M::Separator,
                localized_group(
                    "explorer.menus.redis_database_bulk_edit_group",
                    vec![
                        action(
                            "explorer.menus.redis_database_delete_by_pattern",
                            A::RedisBulkDelete,
                            availability.can_mutate,
                        ),
                        action(
                            "explorer.menus.redis_database_set_ttl_by_pattern",
                            A::RedisBulkTtl,
                            availability.can_mutate,
                        ),
                    ],
                ),
                localized_group(
                    "explorer.menus.redis_database_import_export_group",
                    vec![
                        action(
                            "explorer.menus.redis_database_import_commands",
                            A::RedisImportCommands,
                            availability.can_mutate,
                        ),
                        action(
                            "explorer.menus.redis_database_export_commands",
                            A::RedisExportCommands,
                            availability.has_connection,
                        ),
                    ],
                ),
                localized_group("explorer.menus.redis_database_tools_group", tools),
                M::Separator,
                copy_name(),
                action(
                    "explorer.menus.redis_database_rename",
                    A::RedisNameDatabase,
                    true,
                ),
                action(
                    "explorer.menus.redis_database_visible_databases",
                    A::RedisVisibleDatabases,
                    true,
                ),
                refresh(availability),
            ]);
        }
        NodeKind::RedisKeyFolder { .. } => {
            entries.extend([
                action(
                    "explorer.menus.redis_folder_copy_scan",
                    A::RedisCopyCommand,
                    true,
                ),
                action(
                    "explorer.menus.redis_folder_scan_more",
                    A::RedisScanMore,
                    availability.has_connection && availability.redis_scan_more,
                ),
                action(
                    "explorer.menus.redis_folder_key_table",
                    A::RedisKeyTable,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_folder_memory_analyzer",
                    A::RedisMemoryAnalyzer,
                    availability.has_connection,
                ),
                M::Separator,
                action(
                    "explorer.menus.redis_folder_delete_keys",
                    A::RedisBulkDelete,
                    availability.can_mutate,
                ),
                action(
                    "explorer.menus.redis_folder_set_ttl",
                    A::RedisBulkTtl,
                    availability.can_mutate,
                ),
                action(
                    "explorer.menus.redis_folder_export_commands",
                    A::RedisExportCommands,
                    availability.has_connection,
                ),
                M::Separator,
                action(
                    "explorer.menus.redis_folder_refresh",
                    A::Refresh,
                    !availability.is_loading,
                ),
            ]);
        }
        NodeKind::RedisKey { .. } => {
            entries.clear();
            entries.extend([
                action(
                    "explorer.menus.redis_key_open_value",
                    A::RedisOpenValue,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_key_open_query",
                    A::RedisOpenInQueryTab,
                    availability.has_connection,
                ),
                M::Separator,
                action(
                    "explorer.menus.redis_key_rename",
                    A::RedisRenameKey,
                    availability.can_mutate,
                ),
                localized_group(
                    "explorer.menus.redis_key_expiry_group",
                    vec![
                        action(
                            "explorer.menus.redis_key_set_ttl",
                            A::RedisSetTtl,
                            availability.can_mutate,
                        ),
                        action(
                            "explorer.menus.redis_key_remove_expiry",
                            A::RedisPersist,
                            availability.can_mutate,
                        ),
                    ],
                ),
                localized_group(
                    "explorer.menus.redis_key_copy_to_group",
                    vec![
                        action(
                            "explorer.menus.redis_key_copy_to_database",
                            A::RedisCopyToDatabase,
                            availability.can_mutate,
                        ),
                        action(
                            "explorer.menus.redis_key_copy_to_connection",
                            A::RedisCopyToConnection,
                            availability.has_connection,
                        ),
                    ],
                ),
                M::Separator,
                localized_group(
                    "explorer.menus.redis_key_copy_group",
                    vec![
                        copy_name(),
                        action(
                            "explorer.menus.redis_key_copy_command",
                            A::RedisCopyCommand,
                            true,
                        ),
                    ],
                ),
                M::Separator,
                action(
                    "explorer.menus.redis_key_delete",
                    A::RedisDeleteKey,
                    availability.can_mutate,
                ),
            ]);
        }
        NodeKind::RedisIndexesFolder => {
            entries.extend([action(
                "explorer.menus.redis_indexes_refresh",
                A::Refresh,
                !availability.is_loading,
            )]);
        }
        NodeKind::RedisGraphsFolder => {
            entries.extend([action(
                "graph.engines.falkordb.menu_refresh",
                A::Refresh,
                !availability.is_loading,
            )]);
        }
        NodeKind::RedisGraph { .. } => {
            entries.extend([
                action(
                    "graph.engines.falkordb.menu_open",
                    A::RedisGraphOpen,
                    availability.has_connection,
                ),
                action(
                    "graph.engines.falkordb.menu_stats",
                    A::RedisGraphStats,
                    availability.has_connection,
                ),
                action(
                    "graph.engines.falkordb.menu_explain",
                    A::RedisGraphExplain,
                    availability.has_connection,
                ),
                action(
                    "graph.engines.falkordb.menu_profile",
                    A::RedisGraphProfile,
                    availability.has_connection,
                ),
                M::Separator,
                action(
                    "graph.engines.falkordb.menu_delete",
                    A::RedisGraphDelete,
                    availability.can_mutate,
                ),
            ]);
        }
        NodeKind::RedisGraphLabel { .. } => {
            entries.extend([action(
                "graph.engines.falkordb.menu_open_label",
                A::RedisGraphOpen,
                availability.has_connection,
            )]);
        }
        NodeKind::RedisIndex { .. } => {
            entries.extend([
                action(
                    "explorer.menus.redis_index_open",
                    A::RedisIndexInfo,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_index_query",
                    A::RedisIndexQuery,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_index_explain",
                    A::RedisIndexExplain,
                    availability.has_connection,
                ),
                action(
                    "explorer.menus.redis_index_profile",
                    A::RedisIndexProfile,
                    availability.has_connection,
                ),
                M::Separator,
                action(
                    "explorer.menus.redis_index_drop",
                    A::RedisIndexDrop,
                    availability.can_mutate,
                ),
            ]);
        }
        // The listing's note row is not an object: no Copy Name, only the
        // two ways to see more of the listing it describes.
        NodeKind::RedisNote { listing } => {
            entries.clear();
            entries.extend([
                action(
                    "explorer.menus.redis_note_load_more",
                    A::RedisLoadMore,
                    listing.hidden_rows() > 0,
                ),
                action(
                    "explorer.menus.redis_note_scan_more",
                    A::RedisScanMore,
                    availability.has_connection && listing.scan_incomplete(),
                ),
            ]);
        }
        _ => {
            entries.pop();
        }
    }
    entries
}

/// The Tools submenu for a node kind. Every tool runs SQL against the node, so
/// the whole submenu is disabled without a connection to run it on.
fn tools_submenu(tools: &'static [ExplorerTool], availability: &MenuAvailability) -> MenuEntry {
    MenuEntry::SubmenuOwned {
        label: crate::localization::text("explorer.menus.tools_group"),
        enabled: availability.has_connection,
        entries: tools
            .iter()
            .map(|tool| MenuEntry::ActionOwned {
                label: tool.label(),
                action: ExplorerMenuAction::Tool(*tool),
                enabled: availability.has_connection,
            })
            .collect(),
    }
}

fn localized_group(key: &'static str, entries: Vec<MenuEntry>) -> MenuEntry {
    MenuEntry::SubmenuOwned {
        label: crate::localization::text(key),
        entries,
        enabled: true,
    }
}

pub(super) fn localized_action(
    key: &'static str,
    action: ExplorerMenuAction,
    enabled: bool,
) -> MenuEntry {
    MenuEntry::ActionOwned {
        label: crate::localization::text(key),
        action,
        enabled,
    }
}

/// The tool windows for a node kind as plain items, for menus that list them
/// inside a larger Tools group.
fn tool_items(tools: &'static [ExplorerTool], availability: &MenuAvailability) -> Vec<MenuEntry> {
    tools
        .iter()
        .map(|tool| MenuEntry::ActionOwned {
            label: tool.label(),
            action: ExplorerMenuAction::Tool(*tool),
            enabled: availability.has_connection,
        })
        .collect()
}

fn copy_name() -> MenuEntry {
    MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.copy_name"),
        action: ExplorerMenuAction::CopyName,
        enabled: true,
    }
}

/// Copy Name and Copy Qualified Name (plus a routine's invocation script),
/// the Copy group on the large object menus.
fn copy_submenu(extra: Option<MenuEntry>) -> MenuEntry {
    let mut entries = vec![
        copy_name(),
        MenuEntry::ActionOwned {
            label: crate::localization::text("explorer.menus.copy_qualified_name"),
            action: ExplorerMenuAction::CopyQualifiedName,
            enabled: true,
        },
    ];
    entries.extend(extra);
    localized_group("explorer.menus.copy_group", entries)
}

/// The large menus' footer Pin submenu: Pin / Unpin, then the pin-group
/// choices (kept in one entry so those menus' top level stays short).
fn pin(availability: &MenuAvailability) -> MenuEntry {
    let MenuEntry::SubmenuOwned {
        entries: groups, ..
    } = pin_group_submenu("explorer.menus.pin_to_group", availability)
    else {
        unreachable!("pin_group_submenu builds a submenu");
    };
    let mut entries = vec![
        MenuEntry::ActionOwned {
            label: crate::localization::text("explorer.menus.pin_unpin"),
            action: ExplorerMenuAction::ToggleFavorite,
            enabled: true,
        },
        MenuEntry::Separator,
    ];
    entries.extend(groups);
    localized_group("explorer.menus.pin_submenu", entries)
}

fn refresh(availability: &MenuAvailability) -> MenuEntry {
    MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.refresh"),
        action: ExplorerMenuAction::Refresh,
        enabled: !availability.is_loading,
    }
}

fn properties() -> MenuEntry {
    MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.properties"),
        action: ExplorerMenuAction::Properties,
        enabled: true,
    }
}

/// CREATE To ▸ New Query Window / Clipboard, inside Script As.
fn create_to_submenu() -> MenuEntry {
    MenuEntry::SubmenuOwned {
        label: crate::localization::text("explorer.menus.create_to_group"),
        enabled: true,
        entries: vec![
            MenuEntry::ActionOwned {
                label: crate::localization::text("explorer.menus.create_to_new_query"),
                action: ExplorerMenuAction::CreateTo {
                    destination: ScriptDestination::NewQuery,
                },
                enabled: true,
            },
            MenuEntry::ActionOwned {
                label: crate::localization::text("explorer.menus.create_to_clipboard"),
                action: ExplorerMenuAction::CreateTo {
                    destination: ScriptDestination::Clipboard,
                },
                enabled: true,
            },
        ],
    }
}

/// View Dependencies + Find Usages.
fn dependencies_submenu(enabled: bool) -> MenuEntry {
    localized_group(
        "explorer.menus.dependencies_group",
        vec![
            MenuEntry::ActionOwned {
                label: crate::localization::text("explorer.menus.view_dependencies"),
                action: ExplorerMenuAction::ViewDependencies,
                enabled,
            },
            MenuEntry::ActionOwned {
                label: crate::localization::text("explorer.menus.find_usages"),
                action: ExplorerMenuAction::FindUsages,
                enabled,
            },
        ],
    )
}

/// The AI submenu for an object; tables also offer Find Join Path.
fn ai_submenu(noun: &'static str, join_path: bool) -> MenuEntry {
    let (ask, generate) = match noun {
        "table" => (
            "explorer.menus.ai_ask_table",
            "explorer.menus.ai_generate_table",
        ),
        "view" => (
            "explorer.menus.ai_ask_view",
            "explorer.menus.ai_generate_view",
        ),
        "procedure" => (
            "explorer.menus.ai_ask_procedure",
            "explorer.menus.ai_generate_procedure",
        ),
        _ => (
            "explorer.menus.ai_ask_function",
            "explorer.menus.ai_generate_function",
        ),
    };
    let mut entries = vec![
        MenuEntry::ActionOwned {
            label: crate::localization::text(ask),
            action: ExplorerMenuAction::AskSchema,
            enabled: true,
        },
        MenuEntry::ActionOwned {
            label: crate::localization::text(generate),
            action: ExplorerMenuAction::GenerateSql,
            enabled: true,
        },
    ];
    if join_path {
        entries.push(MenuEntry::ActionOwned {
            label: crate::localization::text("explorer.menus.ai_find_join_path"),
            action: ExplorerMenuAction::FindJoinPath,
            enabled: true,
        });
    }
    entries.push(MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.ai_pin_context"),
        action: ExplorerMenuAction::PinToContext,
        enabled: true,
    });
    localized_group("explorer.menus.ai_group", entries)
}

/// Menu label shared by the table/view submenu and the results export menu.
#[cfg(test)]
pub const GENERATE_MODEL_LABEL: &str = "Generate Model";
/// Menu label for the schema/database node's every-table variant.
#[cfg(test)]
pub const GENERATE_ALL_MODELS_LABEL: &str = "Generate Models for All Tables";

/// The Generate Model submenu for a table or view: one entry per language
/// opening a new tab, then a Copy to Clipboard submenu with the same
/// languages. Reads live column metadata, so it needs a connection.
fn generate_model_submenu(availability: &MenuAvailability) -> MenuEntry {
    let enabled = availability.has_connection;
    let languages = |destination: ScriptDestination| -> Vec<MenuEntry> {
        ModelLanguage::all()
            .iter()
            .map(|language| MenuEntry::ActionOwned {
                label: language.label(),
                action: ExplorerMenuAction::GenerateModel {
                    language: *language,
                    destination: destination.clone(),
                },
                enabled,
            })
            .collect()
    };
    let mut entries = languages(ScriptDestination::NewQuery);
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::SubmenuOwned {
        label: crate::localization::text("explorer.menus.generate_model_clipboard_group"),
        enabled,
        entries: languages(ScriptDestination::Clipboard),
    });
    MenuEntry::SubmenuOwned {
        label: crate::localization::text("explorer.menus.generate_model_group"),
        enabled,
        entries,
    }
}

/// The every-table variant for schema and database nodes: one file, one
/// model per table, into a new tab.
fn generate_all_models_submenu(availability: &MenuAvailability) -> MenuEntry {
    let enabled = availability.has_connection;
    MenuEntry::SubmenuOwned {
        label: crate::localization::text("explorer.menus.generate_all_models_group"),
        enabled,
        entries: ModelLanguage::all()
            .iter()
            .map(|language| MenuEntry::ActionOwned {
                label: language.label(),
                action: ExplorerMenuAction::GenerateModelsForAll {
                    language: *language,
                },
                enabled,
            })
            .collect(),
    }
}

/// A single entry in the context menu.
#[derive(Clone, Debug)]
pub enum MenuEntry {
    Action {
        label: &'static str,
        action: ExplorerMenuAction,
        enabled: bool,
    },
    /// An action whose label is data (a user template's name), not a literal.
    ActionOwned {
        label: String,
        action: ExplorerMenuAction,
        enabled: bool,
    },
    SubmenuOwned {
        label: String,
        entries: Vec<MenuEntry>,
        enabled: bool,
    },
    Separator,
}

/// One user template offered under an object menu's Custom Actions submenu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CustomActionEntry {
    pub name: String,
    pub mode: sqlly_services::ExplorerActionMode,
}

/// Feature-availability flags that gate menu items. The tree renderer
/// populates these from its own state without performing any database I/O.
#[derive(Clone, Debug, Default)]
pub struct MenuAvailability {
    /// This node's own server has been observed connected (per-server state —
    /// any number of servers can be connected at once).
    pub is_connected: bool,
    /// This node is currently fetching children.
    pub is_loading: bool,
    /// Whether data-changing SQL may be offered for this node — gates DELETE
    /// all rows / TRUNCATE / DROP TABLE.
    ///
    /// This asks the connection's [`SafetyFeatures`], which is the whole point
    /// of the guardrails the product is sold on. It used to be spelled
    /// `self.active.is_some()` — "some server is active" — so a connection with
    /// SELECT-only enforced still offered DROP TABLE, and the safety model that
    /// is loaded, persisted, editable and unit-tested had no bearing on the one
    /// menu that could hurt someone.
    ///
    /// [`SafetyFeatures`]: crate::mutation_review::SafetyFeatures
    pub can_mutate: bool,
    /// Whether there is a connection to run *anything* against — gates the
    /// read-only actions (Select Top 1000, scripting, properties).
    ///
    /// Distinct from `can_mutate`: reading is not writing. The two were
    /// assigned the identical expression, which is how a SELECT-only connection
    /// came to offer DROP TABLE.
    pub has_connection: bool,
    /// The node's engine, so engine-specific submenus (Maintenance) list
    /// that engine's vocabulary — VACUUM on PostgreSQL, DBCC CHECKDB on SQL
    /// Server — instead of one generic list that half-fails.
    pub db: DatabaseType,
    /// User templates flagged as explorer actions for this node's kind,
    /// listed under the Custom Actions submenu. Empty when the node kind is
    /// not actionable or no templates qualify.
    pub custom_actions: Vec<CustomActionEntry>,
    /// The saved connections come from a relay proxy and are read-only:
    /// Duplicate / Delete / Add Server disable (Edit still opens the editor,
    /// which shows the profile read-only).
    pub connections_read_only: bool,
    /// Redis key browser: this node's listing stopped at its SCAN budget and
    /// can be continued (its note row holds a live cursor).
    pub redis_scan_more: bool,
    /// This node's server's named pin groups (id, name) in display order,
    /// listed under Pin to Group / Move to Group.
    pub pin_groups: Vec<(uuid::Uuid, String)>,
}
pub(crate) fn menu_entries_for_context(
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;

    // Every data-model object leads with Copy Name + Copy Qualified Name.
    let with_copy = |mut rest: Vec<MenuEntry>| -> Vec<MenuEntry> {
        let mut entries = copy_menu_entries();
        entries.append(&mut rest);
        entries
    };

    // Kinds with no qualified form and nothing to pin — servers, databases,
    // schemas, grouping folders, Azure nodes — still lead with Copy Name, so
    // every row in the tree can hand you its name.
    let with_copy_name = |mut rest: Vec<MenuEntry>| -> Vec<MenuEntry> {
        let mut entries = copy_name_only_entries();
        entries.append(&mut rest);
        entries
    };

    // A Redis connection's tree is the key browser: its databases, prefix
    // folders and keys get command menus; the server node keeps the
    // ordinary connection menu.
    if availability.db.is_command_engine() && !matches!(ctx.kind, NodeKind::Server { .. }) {
        return redis_menu_entries(ctx, availability);
    }

    if availability.db.is_document_store() && !matches!(ctx.kind, NodeKind::Server { .. }) {
        return super::docstore::menu_entries(ctx, availability);
    }
    // A semantic model is read with DAX and never written: its objects get
    // their own short menus.
    if availability.db.is_dax() && !matches!(ctx.kind, NodeKind::Server { .. }) {
        return model_menu_entries(ctx, availability);
    }

    if let Some(entries) = crate::graph::schema_tree::menu_entries(&ctx.kind, availability) {
        return entries;
    }

    if availability.db.is_lance() && matches!(ctx.kind, NodeKind::Table { .. }) {
        return super::lance_menu::lance_table_menu_entries(
            &super::lance_menu::LanceMenuFacts::from_context(ctx, availability),
        );
    }
    if let NodeKind::LanceRef(_) = &ctx.kind {
        return super::lance_menu::lance_ref_menu_entries(
            &super::lance_menu::LanceMenuFacts::from_context(ctx, availability),
        );
    }

    let kusto = super::kusto::menu_entries(&ctx.kind, availability);
    let mut entries = match &ctx.kind {
        _ if kusto.is_some() => with_copy(kusto.unwrap_or_default()),
        // The large menus lay out their own groups (Copy and Pin sit in the
        // footer with Refresh and Properties) so the actions people reach for
        // first lead: New Query on a database, Select Top 1000 on a table.
        NodeKind::Server { .. } => server_menu_entries(ctx, availability),
        NodeKind::Database(database) => {
            let hidden = ctx
                .profile
                .as_deref()
                .map_or(0, |p| p.hidden_schema_count(database));
            database_menu_entries(availability, hidden)
        }
        NodeKind::SchemaFolder { .. } => with_copy_name(schema_folder_menu_entries(availability)),
        NodeKind::Table { .. } => table_menu_entries(ctx, availability),
        NodeKind::View { .. } => view_menu_entries(&ctx.kind, availability),
        NodeKind::Procedure { .. } => procedure_menu_entries(&ctx.kind, availability),
        NodeKind::Function { .. } => function_menu_entries(&ctx.kind, availability),
        NodeKind::Column => with_copy(column_menu_entries()),
        NodeKind::Parameter { .. } => with_copy(parameter_menu_entries()),
        NodeKind::Index { .. } => with_copy(index_menu_entries(availability)),
        NodeKind::Statistic { .. } | NodeKind::Type { .. } | NodeKind::ForeignKey { .. } => {
            with_copy(child_object_menu_entries())
        }
        NodeKind::DatasetVersion(node) => super::lance_menu::lance_version_menu_entries(
            &super::lance_menu::LanceMenuFacts::from_context(ctx, availability),
            node.is_current,
        ),
        NodeKind::Trigger { .. }
        | NodeKind::Sequence { .. }
        | NodeKind::Synonym { .. }
        | NodeKind::Event { .. }
        | NodeKind::MaterializedView { .. }
        | NodeKind::Constraint { .. }
        | NodeKind::Extension { .. } => {
            with_copy(scriptable_leaf_menu_entries(&ctx.kind, availability))
        }
        NodeKind::ViewsFolder => {
            let mut entries = vec![
                localized_action(
                    "explorer.menus.views_folder_new_view",
                    A::NewView,
                    availability.has_connection
                        && crate::view_designer_model::view_designer_supported(availability.db),
                ),
                MenuEntry::Separator,
            ];
            entries.extend(with_copy_name(folder_menu_entries(availability)));
            entries
        }
        NodeKind::Package { .. } => with_copy(package_menu_entries(availability)),
        NodeKind::ExternalTable { .. } => with_copy(external_table_menu_entries(availability)),
        NodeKind::TablesFolder
        | NodeKind::ProgrammabilityFolder
        | NodeKind::IndexesFolder { .. }
        | NodeKind::VersionsFolder { .. }
        | NodeKind::LanceFolder { .. }
        | NodeKind::StatisticsFolder { .. }
        | NodeKind::ForeignKeysFolder { .. }
        | NodeKind::TypesFolder
        | NodeKind::TriggersFolder { .. }
        | NodeKind::ConstraintsFolder { .. }
        | NodeKind::PartitionsFolder { .. }
        | NodeKind::DatabaseTriggersFolder
        | NodeKind::SequencesFolder
        | NodeKind::SynonymsFolder
        | NodeKind::EventsFolder
        | NodeKind::MaterializedViewsFolder
        | NodeKind::PackagesFolder
        | NodeKind::ExternalTablesFolder => with_copy_name(folder_menu_entries(availability)),
        NodeKind::ExtensionsFolder => {
            let mut entries = with_copy_name(folder_menu_entries(availability));
            entries.insert(
                3,
                localized_action(
                    "explorer.menus.extensions_install",
                    A::InstallExtension,
                    availability.can_mutate,
                ),
            );
            entries
        }
        NodeKind::Error => with_copy_name(vec![localized_action(
            "explorer.menus.error_refresh",
            A::Refresh,
            true,
        )]),
        NodeKind::AzureAccount
        | NodeKind::AzureSubscription
        | NodeKind::AzureArcFolder
        | NodeKind::AzureArcMachine
        | NodeKind::AzureSqlServer => with_copy_name(vec![localized_action(
            "explorer.menus.azure_refresh",
            A::Refresh,
            true,
        )]),
        NodeKind::AzureDatabase(_) => with_copy_name(vec![localized_action(
            "explorer.menus.azure_database_link_connect",
            A::Connect,
            true,
        )]),
        NodeKind::PinnedFolder { .. } => with_copy_name(vec![
            localized_action("explorer.menus.pin_group_rename", A::RenamePinGroup, true),
            localized_action("explorer.menus.pin_group_delete", A::DeletePinGroup, true),
        ]),
        NodeKind::Pinned { .. } => with_copy_name(vec![
            localized_action("explorer.menus.pinned_unpin", A::Unpin, true),
            localized_action("explorer.menus.pinned_move_up", A::MovePinnedUp, true),
            localized_action("explorer.menus.pinned_move_down", A::MovePinnedDown, true),
            pin_group_submenu("explorer.menus.move_to_group", availability),
        ]),
        // Group headers and anything else without its own menu: the name is
        // still copyable, so a bare Copy Name (no trailing separator) stands in.
        _ => copy_name_only_entries_trimmed(),
    };
    if availability.db.is_lance() {
        match &ctx.kind {
            NodeKind::Server { .. } | NodeKind::Database(_) => {
                let facts = super::lance_menu::LanceMenuFacts::from_context(ctx, availability);
                entries.splice(0..0, super::lance_menu::lance_database_menu_entries(&facts));
            }
            NodeKind::TablesFolder => {
                let facts = super::lance_menu::LanceMenuFacts::from_context(ctx, availability);
                entries.splice(0..0, super::lance_menu::lance_new_table_entries(&facts));
            }
            NodeKind::LanceFolder {
                content: super::lance_menu::LanceFolderContent::Namespaces,
                ..
            } => {
                let facts = super::lance_menu::LanceMenuFacts::from_context(ctx, availability);
                entries.splice(
                    0..0,
                    super::lance_menu::lance_namespace_folder_entries(&facts),
                );
            }
            _ => {}
        }
    }
    if let Some(schema) = flat_mode_object_schema(ctx, availability) {
        add_hide_object_schema(&mut entries, schema, availability);
    }
    insert_pin_to_group(&mut entries, availability);
    insert_extent_xray(&mut entries, ctx, availability);
    insert_kql_references(&mut entries, ctx, availability);
    super::kusto::insert_studio_entries(&mut entries, ctx, availability);
    insert_warehouse_table_actions(&mut entries, ctx, availability);
    insert_clickhouse_studios(&mut entries, ctx, availability);
    insert_oracle_studio(&mut entries, ctx, availability);
    entries
}

/// Oracle server and database nodes expose Oracle Enterprise Studio inside
/// their Tools submenu.
fn insert_oracle_studio(
    entries: &mut [MenuEntry],
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) {
    if availability.db.connection_kind() != sqlly_lang::sqlmodel::ConnectionKind::OracleNet
        || !matches!(ctx.kind, NodeKind::Server { .. } | NodeKind::Database(_))
    {
        return;
    }
    let Some(MenuEntry::SubmenuOwned { entries: tools, .. }) =
        entries.iter_mut().find(|e| is_tools_submenu(e))
    else {
        return;
    };
    if !matches!(tools.last(), Some(MenuEntry::Separator) | None) {
        tools.push(MenuEntry::Separator);
    }
    tools.push(localized_action(
        "explorer.capabilities.tool_oracle_enterprise_studio",
        ExplorerMenuAction::OracleEnterpriseStudio,
        availability.has_connection,
    ));
}

/// ClickHouse server, database, and table nodes expose Health Doctor and
/// Storage Studio inside their Tools submenu so diagnostics and part/mutation
/// inspection open pre-scoped to the right-clicked target.
fn insert_clickhouse_studios(
    entries: &mut [MenuEntry],
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) {
    if availability.db.connection_kind() != sqlly_lang::sqlmodel::ConnectionKind::ClickHouseHttp
        || !matches!(
            ctx.kind,
            NodeKind::Server { .. } | NodeKind::Database(_) | NodeKind::Table { .. }
        )
    {
        return;
    }
    let Some(MenuEntry::SubmenuOwned { entries: tools, .. }) =
        entries.iter_mut().find(|e| is_tools_submenu(e))
    else {
        return;
    };
    if !matches!(tools.last(), Some(MenuEntry::Separator) | None) {
        tools.push(MenuEntry::Separator);
    }
    if matches!(ctx.kind, NodeKind::Server { .. } | NodeKind::Database(_)) {
        tools.push(localized_action(
            "explorer.menus.clickhouse_health_doctor",
            ExplorerMenuAction::ClickHouseHealthDoctor,
            availability.has_connection,
        ));
    }
    tools.push(localized_action(
        "explorer.menus.clickhouse_storage_studio",
        ExplorerMenuAction::ClickHouseStorageStudio,
        availability.has_connection,
    ));
}

/// Menus of everything under a semantic model connection.
fn model_menu_entries(
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    let connected = availability.has_connection;
    let explore = || {
        localized_action(
            "semantic_model.menu.explorer",
            A::ModelExplorer,
            connected && ctx.profile.is_some(),
        )
    };
    let copy = || localized_action("explorer.menus.copy_name", A::CopyName, true);
    let refresh = || refresh(availability);
    match &ctx.kind {
        NodeKind::Database(_) => vec![
            localized_action("explorer.menus.database_new_query", A::NewQuery, true),
            explore(),
            MenuEntry::Separator,
            copy(),
            refresh(),
        ],
        NodeKind::Table { .. } => vec![
            localized_action(
                "semantic_model.menu.top_rows",
                A::SelectTopRows { limit: 1000 },
                connected,
            ),
            localized_action("explorer.menus.table_count_rows", A::CountRows, connected),
            MenuEntry::Separator,
            explore(),
            MenuEntry::Separator,
            copy(),
            refresh(),
        ],
        NodeKind::TablesFolder | NodeKind::SchemaFolder { .. } => {
            vec![explore(), MenuEntry::Separator, copy(), refresh()]
        }
        NodeKind::Error => vec![copy(), refresh()],
        _ => vec![copy()],
    }
}

/// Kusto tables offer Extent X-ray right after Count Rows (read-only, so a
/// connection is all it needs).
fn insert_extent_xray(
    entries: &mut Vec<MenuEntry>,
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) {
    // The browser build has no Extent X-ray tab.
    if cfg!(target_arch = "wasm32")
        || !matches!(ctx.kind, NodeKind::Table { .. })
        || !availability.db.is_kql()
    {
        return;
    }
    let at = entries
        .iter()
        .position(|entry| {
            matches!(
                entry,
                MenuEntry::Action { action, .. } | MenuEntry::ActionOwned { action, .. }
                    if *action == ExplorerMenuAction::CountRows
            )
        })
        .map_or(0, |at| at + 1);
    entries.insert(
        at,
        localized_action(
            "extent_xray.menu.table_action",
            ExplorerMenuAction::ExtentXray,
            availability.has_connection,
        ),
    );
}

/// Kusto tables, views and functions go into the open query by name; one
/// with columns also as an empty `datatable`.
fn insert_kql_references(
    entries: &mut Vec<MenuEntry>,
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) {
    let has_columns = matches!(
        ctx.kind,
        NodeKind::Table { .. }
            | NodeKind::View { .. }
            | NodeKind::MaterializedView { .. }
            | NodeKind::ExternalTable { .. }
    );
    if !availability.db.is_kql() || !(has_columns || matches!(ctx.kind, NodeKind::Function { .. }))
    {
        return;
    }
    entries.push(MenuEntry::Separator);
    entries.push(localized_action(
        "kql_editor.insert.reference",
        ExplorerMenuAction::InsertKqlReference,
        true,
    ));
    if has_columns {
        entries.push(localized_action(
            "kql_editor.insert.empty_datatable",
            ExplorerMenuAction::InsertKqlDatatable,
            true,
        ));
    }
}

/// Cloud warehouse table nodes expose engine-specific shortcuts (zero-cost
/// preview, Time Travel, Zero-Copy Clone, Delta Lake inspection, Redshift
/// storage & vacuum maintenance) right after Count Rows.
fn insert_warehouse_table_actions(
    entries: &mut Vec<MenuEntry>,
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) {
    if !matches!(ctx.kind, NodeKind::Table { .. }) {
        return;
    }
    use ExplorerMenuAction as A;
    let extra: Vec<MenuEntry> = match availability.db {
        DatabaseType::BigQuery => vec![
            localized_action(
                "warehouse.explorer.free_preview_rows",
                A::WarehouseFreePreviewRows,
                availability.has_connection,
            ),
            localized_action(
                "warehouse.explorer.time_travel_query",
                A::WarehouseTimeTravelQuery,
                true,
            ),
            localized_action(
                "warehouse.explorer.zero_copy_clone",
                A::WarehouseZeroCopyClone,
                availability.can_mutate,
            ),
        ],
        DatabaseType::Snowflake => vec![
            localized_action(
                "warehouse.explorer.time_travel_query",
                A::WarehouseTimeTravelQuery,
                true,
            ),
            localized_action(
                "warehouse.explorer.zero_copy_clone",
                A::WarehouseZeroCopyClone,
                availability.can_mutate,
            ),
            localized_action(
                "warehouse.explorer.snowflake_undrop_table",
                A::WarehouseSnowflakeUndropTable,
                availability.can_mutate,
            ),
        ],
        DatabaseType::Databricks => vec![
            localized_action(
                "warehouse.explorer.time_travel_query",
                A::WarehouseTimeTravelQuery,
                true,
            ),
            localized_action(
                "warehouse.explorer.delta_history",
                A::WarehouseDeltaHistory,
                true,
            ),
            localized_action(
                "warehouse.explorer.delta_detail",
                A::WarehouseDeltaDetail,
                true,
            ),
            localized_action(
                "warehouse.explorer.databricks_optimize_table",
                A::WarehouseDatabricksOptimizeTable,
                availability.can_mutate,
            ),
            localized_action(
                "warehouse.explorer.databricks_restore_table",
                A::WarehouseDatabricksRestoreTable,
                availability.can_mutate,
            ),
        ],
        DatabaseType::Redshift => vec![
            localized_action(
                "warehouse.explorer.redshift_table_health",
                A::WarehouseRedshiftTableHealth,
                true,
            ),
            localized_action(
                "warehouse.explorer.redshift_vacuum_analyze",
                A::WarehouseRedshiftVacuumAnalyze,
                availability.can_mutate,
            ),
            localized_action(
                "warehouse.explorer.redshift_copy_from_s3",
                A::WarehouseRedshiftCopyFromS3,
                availability.can_mutate,
            ),
            localized_action(
                "warehouse.explorer.redshift_unload_to_s3",
                A::WarehouseRedshiftUnloadToS3,
                true,
            ),
        ],
        _ => return,
    };
    let at = entries
        .iter()
        .position(|entry| {
            matches!(
                entry,
                MenuEntry::Action { action, .. } | MenuEntry::ActionOwned { action, .. }
                    if *action == ExplorerMenuAction::CountRows
            )
        })
        .map_or(0, |at| at + 1);
    entries.splice(at..at, extra);
}

/// Pin to Group / Move to Group: Ungrouped, the server's named groups, then
/// New Group….
fn pin_group_submenu(label_key: &'static str, availability: &MenuAvailability) -> MenuEntry {
    use ExplorerMenuAction as A;
    let mut entries = vec![localized_action(
        "explorer.menus.pin_group_ungrouped",
        A::PinToGroup { group: None },
        true,
    )];
    if !availability.pin_groups.is_empty() {
        entries.push(MenuEntry::Separator);
        entries.extend(
            availability
                .pin_groups
                .iter()
                .map(|(id, name)| MenuEntry::ActionOwned {
                    label: name.clone(),
                    action: A::PinToGroup { group: Some(*id) },
                    enabled: true,
                }),
        );
    }
    entries.push(MenuEntry::Separator);
    entries.push(localized_action(
        "explorer.menus.pin_group_new",
        A::NewPinGroup,
        true,
    ));
    localized_group(label_key, entries)
}

/// The small object menus lead with Copy Name / Copy Qualified Name /
/// Pin / Unpin; offer Pin to Group right after that Pin / Unpin. (The large
/// menus carry the same choices in their footer Pin submenu.)
fn insert_pin_to_group(entries: &mut Vec<MenuEntry>, availability: &MenuAvailability) {
    let at = entries.iter().position(|entry| {
        matches!(
            entry,
            MenuEntry::Action { action, .. } | MenuEntry::ActionOwned { action, .. }
                if *action == ExplorerMenuAction::ToggleFavorite
        )
    });
    if let Some(at) = at {
        entries.insert(
            at + 1,
            pin_group_submenu("explorer.menus.pin_to_group", availability),
        );
    }
}

/// The schema of a schema-qualified object listed in the flat `schema.name`
/// layout, where no schema node exists to right-click. `None` in the
/// schema-folders layout (the object's id carries a `:sch:` scope and the
/// schema node has its own Hide Schema), for objects without a schema, and
/// on engines without schemas.
fn flat_mode_object_schema<'a>(
    ctx: &'a ExplorerActionContext,
    availability: &MenuAvailability,
) -> Option<&'a str> {
    let schema = match &ctx.kind {
        NodeKind::Table { schema, .. }
        | NodeKind::View { schema, .. }
        | NodeKind::Procedure { schema, .. }
        | NodeKind::Function { schema, .. }
        | NodeKind::MaterializedView { schema, .. }
        | NodeKind::Type { schema, .. }
        | NodeKind::Sequence { schema, .. }
        | NodeKind::Synonym { schema, .. }
        | NodeKind::Event { schema, .. }
        | NodeKind::Package { schema, .. }
        | NodeKind::ExternalTable { schema, .. } => schema.as_str(),
        _ => return None,
    };
    let flat = !ctx.node_id.contains(":sch:");
    let has_schemas = availability
        .db
        .supports_feature(sqlly_lang::sqlmodel::DbFeature::Schemas);
    (flat && has_schemas && !schema.is_empty()).then_some(schema)
}

/// Hide Schema "<schema>" on a flat-layout object. It goes inside the
/// object's Tools submenu (tables, views, procedures, functions), so the
/// top-level menu does not grow; the small leaf menus (types, sequences,
/// synonyms, events, materialized views) have no submenu, so there it sits
/// after Refresh, or at the end of the footer.
fn add_hide_object_schema(
    entries: &mut Vec<MenuEntry>,
    schema: &str,
    availability: &MenuAvailability,
) {
    let item = MenuEntry::ActionOwned {
        label: crate::localization::format(
            "explorer.menus.object_hide_schema",
            &[("schema", schema)],
        ),
        action: ExplorerMenuAction::HideSchema,
        enabled: !availability.connections_read_only,
    };
    if let Some(MenuEntry::SubmenuOwned { entries: tools, .. }) =
        entries.iter_mut().find(|e| is_tools_submenu(e))
    {
        if !matches!(tools.last(), Some(MenuEntry::Separator) | None) {
            tools.push(MenuEntry::Separator);
        }
        tools.push(item);
        return;
    }
    let after_refresh = entries.iter().position(|e| {
        matches!(
            e,
            MenuEntry::ActionOwned {
                action: ExplorerMenuAction::Refresh,
                ..
            }
        )
    });
    match after_refresh {
        Some(i) => entries.insert(i + 1, item),
        None => entries.push(item),
    }
}

/// An object menu's Tools submenu, recognized by what it holds (generate
/// model, maintenance, custom actions, the deploy cart) rather than by its
/// translated label.
fn is_tools_submenu(entry: &MenuEntry) -> bool {
    fn holds_tool_action(entries: &[MenuEntry]) -> bool {
        entries.iter().any(|e| match e {
            MenuEntry::Action { action, .. } | MenuEntry::ActionOwned { action, .. } => matches!(
                action,
                ExplorerMenuAction::GenerateModel { .. }
                    | ExplorerMenuAction::Maintenance { .. }
                    | ExplorerMenuAction::RunTemplate { .. }
                    | ExplorerMenuAction::AddToDeployCart { .. }
                    | ExplorerMenuAction::Tool(_)
            ),
            MenuEntry::SubmenuOwned { entries, .. } => holds_tool_action(entries),
            MenuEntry::Separator => false,
        })
    }
    matches!(entry, MenuEntry::SubmenuOwned { entries, .. } if holds_tool_action(entries))
}

pub(crate) fn server_menu_entries(
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    // The terminal route for this connection's engine: ready, the binary to
    // install, or the honest blocker — rendered the maintenance-menu way
    // (a disabled item carrying the reason).
    let (terminal_label, terminal_enabled) =
        crate::terminal_launch::menu_item(ctx.profile.as_deref(), availability.db);

    vec![
        localized_action("explorer.menus.server_open_query", A::OpenInNewTab, true),
        M::ActionOwned {
            label: terminal_label,
            action: A::OpenInTerminal,
            enabled: terminal_enabled,
        },
        localized_action(
            "explorer.menus.server_connect",
            A::Connect,
            !availability.is_connected,
        ),
        localized_action(
            "explorer.menus.server_disconnect",
            A::Disconnect,
            availability.is_connected,
        ),
        localized_action(
            "explorer.menus.server_connect_current_query",
            A::ConnectToCurrentQuery,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.server_refresh",
            A::Refresh,
            !availability.is_loading,
        ),
        M::Separator,
        localized_action(
            "explorer.menus.server_new_database",
            A::CreateDatabase,
            availability.is_connected && availability.can_mutate && !availability.db.is_dax(),
        ),
        localized_group(
            "explorer.menus.server_connection_group",
            vec![
                localized_action(
                    "explorer.menus.server_edit_connection",
                    A::EditConnection,
                    true,
                ),
                localized_action(
                    "explorer.menus.server_duplicate_connection",
                    A::DuplicateConnection,
                    !availability.connections_read_only,
                ),
                localized_action(
                    "explorer.menus.server_delete_connection",
                    A::DeleteConnection,
                    !availability.connections_read_only,
                ),
                M::Separator,
                localized_action(
                    "explorer.menus.server_add_server",
                    A::AddServer,
                    !availability.connections_read_only,
                ),
            ],
        ),
        tools_submenu(
            if is_sql_server(availability) {
                SQL_SERVER_TOOLS
            } else {
                SERVER_TOOLS
            },
            availability,
        ),
        M::Separator,
        copy_name(),
        properties(),
    ]
}

pub(crate) fn schema_folder_menu_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    vec![
        localized_action(
            "explorer.menus.schema_browse_objects",
            A::BrowseObjects,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.schema_new_diagram",
            A::NewDiagramStudio,
            true,
        ),
        localized_action(
            "explorer.menus.schema_export_sql",
            A::ExportDatabaseSql,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.schema_export_tables",
            A::ExportTables,
            availability.has_connection,
        ),
        generate_all_models_submenu(availability),
        M::Separator,
        localized_action(
            "explorer.menus.schema_hide",
            A::HideSchema,
            !availability.connections_read_only,
        ),
        localized_action(
            "explorer.menus.schema_refresh",
            A::Refresh,
            !availability.is_loading,
        ),
    ]
}

/// The database menu. `hidden_schemas` is how many schemas this connection
/// hides from the explorer in the database; Show Hidden Schemas is offered
/// only when there are any.
pub(crate) fn database_menu_entries(
    availability: &MenuAvailability,
    hidden_schemas: usize,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use ExplorerTool as T;
    use MenuEntry as M;

    let tool = |t: ExplorerTool| M::ActionOwned {
        label: t.label(),
        action: A::Tool(t),
        enabled: availability.has_connection,
    };

    // Moving data in and out of the database.
    let mut data = vec![
        tool(T::ImportExport),
        localized_action(
            "explorer.menus.database_import_clipboard",
            A::ImportFromClipboard,
            availability.has_connection,
        ),
        M::Separator,
        localized_action(
            "explorer.menus.database_export_sql",
            A::ExportDatabaseSql,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.database_export_tables",
            A::ExportTables,
            availability.has_connection,
        ),
        M::Separator,
    ];
    #[cfg(not(target_arch = "wasm32"))]
    data.extend([tool(T::DataTransfer), tool(T::MaskedCopy)]);
    data.push(tool(T::DataCompare));
    #[cfg(not(target_arch = "wasm32"))]
    data.push(tool(T::MigrationCheck));
    data.extend([tool(T::TestDataGenerator), tool(T::BackupRestore)]);

    // Designing and documenting the schema, and its history.
    let mut schema = vec![
        tool(T::Designers),
        tool(T::QueryBuilder),
        tool(T::RelationshipGraph),
        localized_action(
            "explorer.menus.database_new_diagram",
            A::NewDiagramStudio,
            true,
        ),
        tool(T::GraphStudio),
        tool(T::DocumentSchema),
        M::Separator,
        tool(T::SchemaCompare),
        localized_action(
            "explorer.menus.database_save_snapshot",
            A::SaveSchemaSnapshot,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.database_schema_history",
            A::SchemaHistory,
            availability.has_connection,
        ),
        M::Separator,
        generate_all_models_submenu(availability),
    ];
    #[cfg(not(target_arch = "wasm32"))]
    if is_sql_server(availability)
        && let Some(index) = schema.iter().position(|entry| {
            matches!(
                entry,
                M::ActionOwned {
                    action: A::Tool(T::SchemaCompare),
                    ..
                }
            )
        })
    {
        schema.insert(index + 1, tool(T::Dacpac));
    }
    // Property graph entries sit right after the relationship diagram.
    schema.splice(
        3..3,
        crate::graph::schema_tree::database_menu_entries(availability),
    );
    // Renaming lives with the schema actions so the top level stays within
    // the menu-size budget.
    if sqlly_intel::metadata::database_ddl::supports_rename_database(availability.db) {
        schema.push(M::Separator);
        schema.push(localized_action(
            "explorer.menus.database_rename",
            A::RenameDatabase,
            availability.can_mutate,
        ));
    }

    // Watching and administering it.
    let mut tools = vec![
        tool(T::ActivityMonitor),
        tool(T::QueryInsights),
        tool(T::DiskUsage),
        tool(T::IndexAnalyzer),
        tool(T::ExtendedEvents),
        tool(T::QueryHistory),
        M::Separator,
        tool(T::Security),
        tool(T::SecuritySimulator),
        #[cfg(not(target_arch = "wasm32"))]
        tool(T::AccessReview),
        tool(T::TenantScoping),
        M::Separator,
        maintenance_submenu(MaintenanceScope::Database, availability),
    ];
    if is_sql_server(availability) {
        tools.insert(1, tool(T::QueryProfiler));
    }

    let mut entries = vec![
        // Always first, on every engine (Redis included — see
        // `redis_menu_entries`): opening a query on the database is what a
        // right-click on one is for.
        localized_action(
            "explorer.menus.database_new_query",
            A::NewQuery,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.database_browse_objects",
            A::BrowseObjects,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.database_search_value",
            A::SearchDatabaseValue,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.database_run_sql_file",
            A::RunSqlFile,
            availability.has_connection,
        ),
        M::Separator,
        localized_group("explorer.menus.database_data_group", data),
        localized_group("explorer.menus.database_schema_group", schema),
        localized_group("explorer.menus.database_tools_group", tools),
        M::Separator,
        copy_name(),
        pin(availability),
        refresh(availability),
        localized_action(
            "explorer.menus.database_disconnect",
            A::Disconnect,
            availability.is_connected,
        ),
        properties(),
        M::Separator,
    ];
    entries.push(localized_action(
        "explorer.menus.database_drop",
        A::DropDatabase,
        availability.can_mutate,
    ));
    if hidden_schemas > 0 {
        // Beside Refresh in the footer: it reshapes this database's listing.
        let at = entries
            .iter()
            .position(|e| {
                matches!(
                    e,
                    M::ActionOwned {
                        action: A::Refresh,
                        ..
                    }
                )
            })
            .map_or(entries.len(), |i| i + 1);
        entries.insert(
            at,
            M::ActionOwned {
                label: crate::localization::format(
                    "explorer.menus.database_show_hidden_schemas",
                    &[("count", &hidden_schemas.to_string())],
                ),
                action: A::ShowHiddenSchemas,
                enabled: !availability.connections_read_only,
            },
        );
    }
    entries
}

pub(crate) fn table_menu_entries(
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    let mut tools = vec![
        localized_action(
            "explorer.menus.table_new_diagram",
            A::NewDiagramStudio,
            true,
        ),
        maintenance_submenu(MaintenanceScope::Table, availability),
        generate_model_submenu(availability),
    ];
    tools.extend(object_extras(&ctx.kind, availability));

    vec![
        localized_action(
            "explorer.menus.table_select_top",
            A::SelectTopRows { limit: 1000 },
            true,
        ),
        localized_action(
            "explorer.menus.table_view_data",
            A::ViewData,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.table_filter_data",
            A::FilterData,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.table_count_rows",
            A::CountRows,
            availability.has_connection,
        ),
        M::Separator,
        localized_action("explorer.menus.table_design_query", A::DesignQuery, true),
        localized_action(
            "explorer.menus.table_edit_structure",
            A::EditStructure,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.table_rename",
            A::Rename,
            availability.can_mutate,
        ),
        localized_group(
            "explorer.menus.table_delete_group",
            vec![
                localized_action(
                    "explorer.menus.table_delete_all_rows",
                    A::DeleteAllRows,
                    availability.can_mutate,
                ),
                localized_action(
                    "explorer.menus.table_truncate",
                    A::TruncateTable,
                    availability.can_mutate,
                ),
                M::Separator,
                localized_action(
                    "explorer.menus.table_drop",
                    A::DropTable,
                    availability.can_mutate,
                ),
            ],
        ),
        M::Separator,
        localized_group(
            "explorer.menus.table_script_group",
            vec![
                create_to_submenu(),
                localized_action("explorer.menus.table_script_alter", A::ScriptAlter, true),
                localized_action("explorer.menus.table_script_insert", A::ScriptInsert, true),
                localized_action("explorer.menus.table_script_merge", A::ScriptMerge, true),
            ],
        ),
        localized_group(
            "explorer.menus.table_data_group",
            vec![
                MenuEntry::SubmenuOwned {
                    label: crate::localization::text("explorer.menus.table_save_data_group"),
                    enabled: availability.has_connection,
                    entries: vec![
                        M::ActionOwned {
                            label: "CSV".to_string(),
                            action: A::SaveDataAs {
                                format: TableSaveFormat::Csv,
                            },
                            enabled: true,
                        },
                        M::ActionOwned {
                            label: "Excel".to_string(),
                            action: A::SaveDataAs {
                                format: TableSaveFormat::Excel,
                            },
                            enabled: true,
                        },
                        M::ActionOwned {
                            label: "SQLLY Export".to_string(),
                            action: A::SaveDataAs {
                                format: TableSaveFormat::SqllyExport,
                            },
                            enabled: true,
                        },
                        localized_action(
                            "explorer.menus.table_save_temp_import",
                            A::SaveDataAs {
                                format: TableSaveFormat::NewTempTableImport,
                            },
                            true,
                        ),
                        localized_action(
                            "explorer.menus.table_save_insert",
                            A::SaveDataAs {
                                format: TableSaveFormat::InsertInto,
                            },
                            true,
                        ),
                        localized_action(
                            "explorer.menus.table_save_update_insert",
                            A::SaveDataAs {
                                format: TableSaveFormat::UpdateOrInsert,
                            },
                            true,
                        ),
                    ],
                },
                localized_action(
                    "explorer.menus.table_transfer_data",
                    A::TransferDataTo,
                    availability.has_connection,
                ),
            ],
        ),
        localized_group(
            "explorer.menus.table_dependencies_group",
            vec![
                localized_action(
                    "explorer.menus.table_view_dependencies",
                    A::ViewDependencies,
                    availability.has_connection,
                ),
                localized_action(
                    "explorer.menus.table_find_usages",
                    A::FindUsages,
                    availability.has_connection,
                ),
                localized_action(
                    "explorer.menus.table_focus_relationships",
                    A::FocusInRelationships,
                    availability.has_connection,
                ),
                localized_action(
                    "graph.studio.menu.table_explore",
                    A::ExploreInGraphStudio,
                    availability.has_connection,
                ),
            ],
        ),
        ai_submenu("table", true),
        localized_group("explorer.menus.table_tools_group", tools),
        M::Separator,
        copy_submenu(None),
        pin(availability),
        refresh(availability),
        properties(),
    ]
}

pub(crate) fn view_menu_entries(
    kind: &NodeKind,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    // Design View opens the view itself in the designer; using the view as
    // a source in a new query moves into Tools.
    let mut tools = vec![
        localized_action("explorer.menus.view_design_query", A::DesignQuery, true),
        generate_model_submenu(availability),
    ];
    tools.extend(object_extras(kind, availability));
    let mut scripts = vec![
        create_to_submenu(),
        localized_action(
            "explorer.menus.view_script_alter",
            A::ScriptAlter,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.view_script_drop",
            A::ScriptDrop,
            availability.can_mutate,
        ),
    ];
    scripts.extend(oracle_compile(
        "explorer.menus.view_script_compile",
        availability,
    ));

    let mut entries = vec![
        localized_action(
            "explorer.menus.view_select_top",
            A::SelectTopRows { limit: 1000 },
            true,
        ),
        localized_action(
            "explorer.menus.view_data",
            A::ViewData,
            availability.has_connection,
        ),
        M::Separator,
        localized_action(
            "explorer.menus.view_design_view",
            A::DesignView,
            availability.has_connection
                && crate::view_designer_model::view_designer_supported(availability.db),
        ),
        localized_action(
            "explorer.menus.view_edit_definition",
            A::EditDefinition,
            availability.has_connection,
        ),
    ];
    // Oracle has no statement that renames a view in another schema.
    if !is_oracle(availability) {
        entries.push(localized_action(
            "explorer.menus.view_rename",
            A::Rename,
            availability.can_mutate,
        ));
    }
    entries.extend([
        M::Separator,
        localized_group("explorer.menus.view_script_group", scripts),
        dependencies_submenu(availability.has_connection),
        ai_submenu("view", false),
        localized_group("explorer.menus.view_tools_group", tools),
        M::Separator,
        copy_submenu(None),
        pin(availability),
        refresh(availability),
        properties(),
    ]);
    entries
}

pub(crate) fn procedure_menu_entries(
    kind: &NodeKind,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    let tools = object_extras(kind, availability);
    let mut scripts = vec![
        localized_action(
            "explorer.menus.procedure_script_alter",
            A::ScriptAlter,
            true,
        ),
        localized_action("explorer.menus.procedure_script_drop", A::ScriptDrop, true),
    ];
    scripts.extend(oracle_compile(
        "explorer.menus.procedure_script_compile",
        availability,
    ));
    let mut entries = vec![
        localized_action("explorer.menus.procedure_run", A::RunProcedure, true),
        M::Separator,
        localized_action(
            "explorer.menus.procedure_edit_definition",
            A::EditDefinition,
            true,
        ),
    ];
    // Oracle cannot rename a stored procedure.
    if !is_oracle(availability) {
        entries.push(localized_action(
            "explorer.menus.procedure_rename",
            A::Rename,
            true,
        ));
    }
    entries.extend([
        M::Separator,
        localized_group("explorer.menus.procedure_script_group", scripts),
        dependencies_submenu(true),
        ai_submenu("procedure", false),
    ]);
    if !tools.is_empty() {
        entries.push(localized_group(
            "explorer.menus.procedure_tools_group",
            tools,
        ));
    }
    entries.extend([
        M::Separator,
        copy_submenu(Some(localized_action(
            "explorer.menus.procedure_copy_exec",
            A::CopyInvocation,
            true,
        ))),
        pin(availability),
        properties(),
    ]);
    entries
}

pub(crate) fn function_menu_entries(
    kind: &NodeKind,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    let tools = object_extras(kind, availability);
    let mut scripts = vec![
        localized_action("explorer.menus.function_script_alter", A::ScriptAlter, true),
        localized_action("explorer.menus.function_script_drop", A::ScriptDrop, true),
    ];
    scripts.extend(oracle_compile(
        "explorer.menus.function_script_compile",
        availability,
    ));
    let mut entries = vec![
        localized_action("explorer.menus.function_execute", A::RunProcedure, true),
        M::Separator,
        localized_action(
            "explorer.menus.function_edit_definition",
            A::EditDefinition,
            true,
        ),
    ];
    // Oracle cannot rename a stored function.
    if !is_oracle(availability) {
        entries.push(localized_action(
            "explorer.menus.function_rename",
            A::Rename,
            true,
        ));
    }
    entries.extend([
        M::Separator,
        localized_group("explorer.menus.function_script_group", scripts),
        dependencies_submenu(true),
        ai_submenu("function", false),
    ]);
    if !tools.is_empty() {
        entries.push(localized_group(
            "explorer.menus.function_tools_group",
            tools,
        ));
    }
    entries.extend([
        M::Separator,
        copy_submenu(Some(localized_action(
            "explorer.menus.function_copy_invocation",
            A::CopyInvocation,
            true,
        ))),
        pin(availability),
        properties(),
    ]);
    entries
}

/// The Custom Actions and Deploy Cart submenus for tables, views, procedures,
/// and functions, listed under their Tools submenu. Empty when neither
/// applies — custom actions only appear when a user template targets the
/// node's kind.
fn object_extras(kind: &NodeKind, availability: &MenuAvailability) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    let mut out: Vec<MenuEntry> = Vec::new();
    let Some(object_kind) = super::explorer_object_kind(kind) else {
        return out;
    };
    if !availability.custom_actions.is_empty() {
        out.push(M::SubmenuOwned {
            label: crate::localization::text("explorer.menus.custom_actions_group"),
            enabled: true,
            entries: availability
                .custom_actions
                .iter()
                .map(|ca| M::ActionOwned {
                    label: custom_action_label(ca),
                    action: A::RunTemplate {
                        name: ca.name.clone(),
                    },
                    enabled: availability.has_connection,
                })
                .collect(),
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    if matches!(
        availability.db,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
    ) {
        out.push(localized_action(
            "explorer.menus.find_reports",
            A::FindReports,
            true,
        ));
    }
    // The cart's script generation is native-only (the dump pipeline writes
    // files), so the browser preview never collects into a cart it can't open.
    #[cfg(not(target_arch = "wasm32"))]
    out.push(M::SubmenuOwned {
        label: crate::localization::text("explorer.menus.deploy_cart_group"),
        enabled: true,
        entries: vec![
            localized_action(
                "explorer.menus.deploy_cart_add",
                A::AddToDeployCart {
                    include_data: false,
                },
                true,
            ),
            localized_action(
                "explorer.menus.deploy_cart_add_data",
                A::AddToDeployCart { include_data: true },
                object_kind == sqlly_services::ExplorerObjectKind::Table,
            ),
            M::Separator,
            localized_action("explorer.menus.deploy_cart_open", A::OpenDeployCart, true),
        ],
    });
    out
}

/// A Custom Actions entry's label: Script-mode templates show their name
/// (they open a reviewed tab); Run-mode ones say so, since picking them
/// executes.
pub(crate) fn custom_action_label(entry: &CustomActionEntry) -> String {
    match entry.mode {
        sqlly_services::ExplorerActionMode::Script => entry.name.clone(),
        sqlly_services::ExplorerActionMode::Run => crate::localization::format(
            "explorer.menus.custom_action_run_suffix",
            &[("name", &entry.name)],
        ),
    }
}

/// Copy Name + Copy Qualified Name + a separator — prepended to every
/// data-model object's context menu so a table, view, procedure, function,
/// type, column, index, etc. can all be copied by name or fully qualified.
pub(crate) fn copy_menu_entries() -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    vec![
        localized_action("explorer.menus.copy_name", A::CopyName, true),
        localized_action(
            "explorer.menus.copy_qualified_name",
            A::CopyQualifiedName,
            true,
        ),
        localized_action("explorer.menus.pin_unpin", A::ToggleFavorite, true),
        M::Separator,
    ]
}

/// Copy Name + a separator — prepended to the menus of nodes that carry a name
/// but no qualified form and nothing to pin: servers, databases, schemas,
/// grouping folders, Azure nodes, error rows.
pub(crate) fn copy_name_only_entries() -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    vec![
        localized_action("explorer.menus.copy_name", A::CopyName, true),
        M::Separator,
    ]
}

/// Copy Name on its own, for nodes whose menu would otherwise be empty — no
/// trailing separator, so the menu doesn't end in a rule.
pub(crate) fn copy_name_only_entries_trimmed() -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;

    vec![localized_action(
        "explorer.menus.copy_name",
        A::CopyName,
        true,
    )]
}

pub(crate) fn column_menu_entries() -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;

    let properties = localized_action("explorer.menus.properties", A::Properties, true);
    #[cfg(not(target_arch = "wasm32"))]
    if crate::workbench::Surface::Refactor.is_released() {
        let rename = localized_action(
            "explorer.menus.rename_everywhere",
            A::RenameEverywhere,
            true,
        );
        return vec![rename, properties];
    }
    vec![properties]
}

pub(crate) fn parameter_menu_entries() -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;

    vec![localized_action(
        "explorer.menus.properties",
        A::Properties,
        true,
    )]
}

/// An index: the engine's rebuild / reorganize maintenance, then Properties.
pub(crate) fn index_menu_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    vec![
        maintenance_submenu(MaintenanceScope::Index, availability),
        M::Separator,
        localized_action("explorer.menus.properties", A::Properties, true),
    ]
}

/// Statistics, types, and foreign keys: leaf objects whose whole story lives
/// in the Properties dialog.
pub(crate) fn child_object_menu_entries() -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;

    vec![localized_action(
        "explorer.menus.properties",
        A::Properties,
        true,
    )]
}

pub(crate) fn scriptable_leaf_menu_entries(
    kind: &NodeKind,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;

    let mut entries = vec![
        localized_action(
            "explorer.menus.leaf_script_create",
            A::ScriptCreate,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.leaf_script_drop",
            A::ScriptDrop,
            availability.can_mutate,
        ),
    ];
    match kind {
        // ALTER EVENT is MySQL's; an Oracle job is edited from its script.
        NodeKind::Event { .. } if is_oracle(availability) => {}
        NodeKind::Trigger { .. } => entries.extend(oracle_compile(
            "explorer.menus.trigger_script_compile",
            availability,
        )),
        NodeKind::Event { .. } => entries.push(localized_action(
            "explorer.menus.event_edit",
            A::EditEvent,
            availability.has_connection,
        )),
        NodeKind::MaterializedView { .. } => {
            entries.push(localized_action(
                "explorer.menus.materialized_view_data",
                A::ViewData,
                availability.has_connection,
            ));
            entries.push(localized_action(
                "explorer.menus.materialized_view_refresh",
                A::RefreshMaterializedView,
                availability.can_mutate,
            ));
        }
        _ => {}
    }
    // Of these kinds only triggers and constraints have a Properties page.
    if is_oracle(availability)
        && !matches!(kind, NodeKind::Trigger { .. } | NodeKind::Constraint { .. })
    {
        return entries;
    }
    entries.push(M::Separator);
    entries.push(localized_action(
        "explorer.menus.properties",
        A::Properties,
        true,
    ));
    entries
}

/// A MariaDB or Oracle package: its spec + body source and a DROP PACKAGE script. No
/// Properties page — none of the editor pages describe a package.
pub(crate) fn package_menu_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    let mut entries = vec![
        localized_action(
            "explorer.menus.package_script_create",
            A::ScriptCreate,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.package_script_drop",
            A::ScriptDrop,
            availability.can_mutate,
        ),
    ];
    if let Some(compile) = oracle_compile("explorer.menus.package_script_compile", availability) {
        entries.extend([
            MenuEntry::Separator,
            compile,
            localized_action(
                "explorer.menus.package_script_compile_body",
                A::OracleCompile(crate::oracle_scripts::CompileTarget::PackageBody),
                availability.can_mutate,
            ),
        ]);
    }
    entries
}

/// A SQL Server / Azure SQL / Oracle external table: reads and its CREATE
/// and DROP scripts. The table actions that cannot apply
/// to a table whose rows live elsewhere — editing rows, DELETE/TRUNCATE,
/// structure and index design, maintenance, rename, data import — are left
/// out rather than offered as SQL the server would refuse.
pub(crate) fn external_table_menu_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;
    use MenuEntry as M;
    vec![
        localized_action(
            "explorer.menus.external_table_select_top",
            A::SelectTopRows { limit: 1000 },
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.external_table_count_rows",
            A::CountRows,
            availability.has_connection,
        ),
        M::Separator,
        localized_action(
            "explorer.menus.external_table_script_create",
            A::ScriptCreate,
            availability.has_connection,
        ),
        localized_action(
            "explorer.menus.external_table_script_drop",
            A::ScriptDrop,
            availability.can_mutate,
        ),
    ]
}

pub(crate) fn folder_menu_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    use ExplorerMenuAction as A;

    let mut entries = vec![localized_action(
        "explorer.menus.refresh",
        A::Refresh,
        !availability.is_loading,
    )];
    // Folders have no Properties page to open.
    if !is_oracle(availability) {
        entries.push(localized_action(
            "explorer.menus.properties",
            A::Properties,
            true,
        ));
    }
    entries
}

/// Whether Script As ▸ CREATE To on this node needs the catalog-backed
/// script (fetched by the app) rather than one built from the tree's column
/// list. PostgreSQL's column list reports enums, domains and arrays as
/// `USER-DEFINED`/`ARRAY` and carries no defaults or primary key, so a script
/// built from it does not run.
pub fn create_to_uses_catalog_script(
    db: sqlly_lang::sqlmodel::DatabaseType,
    kind: &NodeKind,
) -> bool {
    db.connection_kind() == sqlly_core::ConnectionKind::PostgresWire
        && matches!(kind, NodeKind::Table { .. } | NodeKind::View { .. })
}

/// Map a typed `ExplorerMenuAction` to the appropriate `SchemaTreeEvent`.
/// SQL-bearing table actions reuse existing events (`OpenSqlInNewTab`,
/// `ScriptTableAs`) so the app handler needs no changes for them. All
/// other actions go through `ExplorerActionRequested`.
/// T-SQL flavored; the menu path resolves the node's engine and calls
/// `action_to_event_for` instead.
#[cfg(test)]
pub(crate) fn action_to_event(
    action: &ExplorerMenuAction,
    ctx: &ExplorerActionContext,
) -> SchemaTreeEvent {
    action_to_event_for(sqlly_lang::sqlmodel::DatabaseType::SqlServer, action, ctx)
}

/// `action_to_event` with the node's concrete engine, so SQL-bearing actions
/// render with that engine's pattern equivalents (row limiting, quoting).
pub(crate) fn action_to_event_for(
    db: sqlly_lang::sqlmodel::DatabaseType,
    action: &ExplorerMenuAction,
    ctx: &ExplorerActionContext,
) -> SchemaTreeEvent {
    use crate::table_actions::{
        QualifiedTable, ScriptObjectKind, alter_table_scaffold_sql_for, count_rows_sql_for,
        create_table_ddl_for, delete_sql_for, drop_constraint_sql_for, drop_object_sql_for,
        select_top_rows_sql_for, truncate_sql_for, view_data_sql_for,
    };

    let schema = ctx.schema.clone().unwrap_or_default();
    let name = ctx.name.clone().unwrap_or_default();
    let qt = QualifiedTable::new(&name).with_schema(&schema);
    // Every SQL-bearing event carries the node's server/database so the app
    // retargets the connection before opening or running the SQL.
    let open_sql = |sql: String| SchemaTreeEvent::OpenSqlInNewTab {
        sql,
        server_id: ctx.server_id,
        database: ctx.database.clone(),
    };
    let script_as = |kind: TableScriptKind| SchemaTreeEvent::ScriptTableAs {
        schema: schema.clone(),
        name: name.clone(),
        kind,
        server_id: ctx.server_id,
        database: ctx.database.clone(),
    };

    match action {
        ExplorerMenuAction::SelectTopRows { limit } => {
            open_sql(select_top_rows_sql_for(db, *limit, &qt))
        }
        ExplorerMenuAction::DesignQuery => SchemaTreeEvent::DesignQuery {
            schema: schema.clone(),
            name: name.clone(),
            server_id: ctx.server_id,
            database: ctx.database.clone(),
        },
        ExplorerMenuAction::KustoRows => {
            open_sql(super::kusto::rows_query(&ctx.kind).unwrap_or_default())
        }
        ExplorerMenuAction::ViewData => open_sql(view_data_sql_for(db, &qt)),
        ExplorerMenuAction::CountRows => open_sql(count_rows_sql_for(db, &qt)),
        ExplorerMenuAction::WarehouseFreePreviewRows => SchemaTreeEvent::RunCommandInNewTab {
            sql: crate::app::warehouse_controls::bigquery_free_preview_sql(
                ctx.database.as_deref(),
                &schema,
                &name,
                crate::app::warehouse_controls::BIGQUERY_FREE_PREVIEW_LIMIT,
            ),
            title: Some(format!("{name} (Preview)")),
            server_id: ctx.server_id,
            database: ctx.database.clone(),
        },
        ExplorerMenuAction::WarehouseTimeTravelQuery => {
            if let Some(sql) = crate::app::warehouse_controls::time_travel_sql(
                db,
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ) {
                open_sql(sql)
            } else {
                SchemaTreeEvent::ExplorerActionRequested {
                    context: ctx.clone(),
                    action: action.clone(),
                }
            }
        }
        ExplorerMenuAction::WarehouseZeroCopyClone => {
            if let Some(sql) = crate::app::warehouse_controls::zero_copy_clone_sql(
                db,
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ) {
                open_sql(sql)
            } else {
                SchemaTreeEvent::ExplorerActionRequested {
                    context: ctx.clone(),
                    action: action.clone(),
                }
            }
        }
        ExplorerMenuAction::WarehouseSnowflakeUndropTable => {
            open_sql(crate::app::warehouse_controls::snowflake_undrop_table_sql(
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ))
        }
        ExplorerMenuAction::WarehouseDeltaHistory => {
            open_sql(crate::app::warehouse_controls::delta_history_sql(
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ))
        }
        ExplorerMenuAction::WarehouseDeltaDetail => {
            open_sql(crate::app::warehouse_controls::delta_detail_sql(
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ))
        }
        ExplorerMenuAction::WarehouseDatabricksOptimizeTable => open_sql(
            crate::app::warehouse_controls::databricks_optimize_table_sql(
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ),
        ),
        ExplorerMenuAction::WarehouseDatabricksRestoreTable => open_sql(
            crate::app::warehouse_controls::databricks_restore_table_sql(
                ctx.database.as_deref(),
                Some(&schema),
                &name,
            ),
        ),
        ExplorerMenuAction::WarehouseRedshiftTableHealth => open_sql(
            crate::app::warehouse_controls::redshift_table_health_sql(Some(&schema), &name),
        ),
        ExplorerMenuAction::WarehouseRedshiftVacuumAnalyze => open_sql(
            crate::app::warehouse_controls::redshift_vacuum_analyze_sql(Some(&schema), &name),
        ),
        ExplorerMenuAction::WarehouseRedshiftCopyFromS3 => open_sql(
            crate::app::warehouse_controls::redshift_copy_from_s3_sql(Some(&schema), &name),
        ),
        ExplorerMenuAction::WarehouseRedshiftUnloadToS3 => open_sql(
            crate::app::warehouse_controls::redshift_unload_to_s3_sql(Some(&schema), &name),
        ),
        ExplorerMenuAction::ScriptInsert => script_as(TableScriptKind::Insert),
        ExplorerMenuAction::ScriptMerge => script_as(TableScriptKind::Merge),
        ExplorerMenuAction::CreateTo { .. } if create_to_uses_catalog_script(db, &ctx.kind) => {
            SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            }
        }
        ExplorerMenuAction::CreateTo { destination: _ } => {
            open_sql(create_table_ddl_for(db, &qt, &ctx.columns))
        }
        ExplorerMenuAction::DeleteAllRows => open_sql(delete_sql_for(db, &qt)),
        ExplorerMenuAction::TruncateTable => open_sql(truncate_sql_for(db, &qt)),
        // Guarded script-first drop (review comment + IF EXISTS).
        ExplorerMenuAction::DropTable => {
            open_sql(drop_object_sql_for(db, ScriptObjectKind::Table, &qt))
        }
        ExplorerMenuAction::ScriptDrop => match &ctx.kind {
            NodeKind::Constraint { table, name, .. } => {
                let table_qt = QualifiedTable::new(table).with_schema(&schema);
                open_sql(drop_constraint_sql_for(db, &table_qt, name))
            }
            NodeKind::Extension { name, .. } => {
                let quoted = db.quote_identifier(name);
                open_sql(format!("DROP EXTENSION IF EXISTS {quoted};"))
            }
            _ => {
                let kind = script_object_kind(&ctx.kind).unwrap_or(ScriptObjectKind::Table);
                let oracle = (db == sqlly_lang::sqlmodel::DatabaseType::Oracle)
                    .then(|| crate::oracle_scripts::drop_sql(kind, &qt))
                    .flatten();
                open_sql(oracle.unwrap_or_else(|| drop_object_sql_for(db, kind, &qt)))
            }
        },
        ExplorerMenuAction::OracleCompile(target) => match script_object_kind(&ctx.kind) {
            Some(kind) if crate::oracle_scripts::can_compile(kind) => {
                open_sql(crate::oracle_scripts::compile_sql(kind, &qt, *target))
            }
            _ => SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            },
        },
        ExplorerMenuAction::RefreshMaterializedView
            if db == sqlly_lang::sqlmodel::DatabaseType::Oracle =>
        {
            open_sql(crate::oracle_scripts::refresh_materialized_view_sql(&qt))
        }
        ExplorerMenuAction::RefreshMaterializedView => {
            let target = qt.schema_qualified_table_for(db);
            open_sql(format!(
                "-- Review, then run.\nREFRESH MATERIALIZED VIEW {target};"
            ))
        }
        ExplorerMenuAction::ScriptCreate
        | ExplorerMenuAction::InstallExtension
        | ExplorerMenuAction::EditEvent => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: action.clone(),
        },
        // Rename routes to the app's reviewed rename dialog (validated new
        // name + SQL preview) instead of scripting a `<new_name>` placeholder.
        ExplorerMenuAction::Rename => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: ExplorerMenuAction::Rename,
        },
        #[cfg(not(target_arch = "wasm32"))]
        ExplorerMenuAction::RenameEverywhere => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: ExplorerMenuAction::RenameEverywhere,
        },
        ExplorerMenuAction::CreateDatabase
        | ExplorerMenuAction::DropDatabase
        | ExplorerMenuAction::RenameDatabase => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: action.clone(),
        },
        ExplorerMenuAction::TransferDataTo => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: ExplorerMenuAction::TransferDataTo,
        },
        ExplorerMenuAction::Graph(_) | ExplorerMenuAction::Lance(_) => {
            SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            }
        }
        ExplorerMenuAction::ExportDatabaseSql => SchemaTreeEvent::ExportDatabaseSql {
            server_id: ctx.server_id,
            database: ctx.database.clone(),
            schema: match &ctx.kind {
                NodeKind::SchemaFolder { schema } => Some(schema.clone()),
                _ => None,
            },
        },
        ExplorerMenuAction::ExportTables => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: ExplorerMenuAction::ExportTables,
        },
        ExplorerMenuAction::ImportFromClipboard => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: ExplorerMenuAction::ImportFromClipboard,
        },
        ExplorerMenuAction::RunSqlFile => SchemaTreeEvent::RunSqlFile {
            server_id: ctx.server_id,
            database: ctx.database.clone(),
        },
        ExplorerMenuAction::BrowseObjects => SchemaTreeEvent::BrowseObjects {
            server_id: ctx.server_id,
            database: ctx.database.clone(),
            schema: ctx.schema.clone(),
        },
        ExplorerMenuAction::SearchDatabaseValue => SchemaTreeEvent::SearchDatabaseValue {
            server_id: ctx.server_id,
            database: ctx.database.clone(),
        },
        // Tables have no stored definition — the ALTER scaffold is generated
        // synchronously here; definition-carrying objects fall through to the
        // app handler, which fetches the source first.
        ExplorerMenuAction::ScriptAlter
            if matches!(script_object_kind(&ctx.kind), Some(ScriptObjectKind::Table)) =>
        {
            open_sql(alter_table_scaffold_sql_for(db, &qt))
        }
        // The key browser's Open Value opens the key view; Open in Query
        // Tab runs the reader at once (the user picked the key, and a read
        // has nothing to review).
        ExplorerMenuAction::RedisOpenValue => match &ctx.kind {
            NodeKind::RedisKey { key, kind, .. } => SchemaTreeEvent::OpenRedisKey {
                key: key.clone(),
                kind: kind.clone(),
                server_id: ctx.server_id,
                database: ctx.database.clone(),
            },
            _ => SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            },
        },
        ExplorerMenuAction::RedisOpenInQueryTab => match &ctx.kind {
            NodeKind::RedisKey { key, kind, .. } => SchemaTreeEvent::RunCommandInNewTab {
                sql: crate::schema_tree::redis::read_command(key, kind),
                title: crate::schema_tree::redis::read_tab_title(key, kind),
                server_id: ctx.server_id,
                database: ctx.database.clone(),
            },
            _ => SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            },
        },
        // The dispatcher knows the connection's engine and writes the read.
        ExplorerMenuAction::StoreBrowse | ExplorerMenuAction::StoreDocuments => {
            SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            }
        }
        // The memory analyzer opens its read-only report pane on the
        // right-clicked database; the dispatcher retargets first.
        ExplorerMenuAction::RedisMemoryAnalyzer
        | ExplorerMenuAction::RedisClusterTopology
        | ExplorerMenuAction::RedisQueues
        | ExplorerMenuAction::ClickHouseHealthDoctor
        | ExplorerMenuAction::ClickHouseStorageStudio
        | ExplorerMenuAction::OracleEnterpriseStudio => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: action.clone(),
        },
        // Search indexes: Open runs FT.INFO at once (a read the user asked
        // for); the query, explain, profile and drop scripts open for
        // editing and review, and the drop confirms when run.
        ExplorerMenuAction::RedisIndexInfo
        | ExplorerMenuAction::RedisIndexQuery
        | ExplorerMenuAction::RedisIndexExplain
        | ExplorerMenuAction::RedisIndexProfile
        | ExplorerMenuAction::RedisIndexDrop => match &ctx.kind {
            NodeKind::RedisIndex { name: index } => {
                use crate::schema_tree::redis as r;
                match action {
                    ExplorerMenuAction::RedisIndexInfo => SchemaTreeEvent::RunCommandInNewTab {
                        sql: r::index_info_command(index),
                        title: None,
                        server_id: ctx.server_id,
                        database: ctx.database.clone(),
                    },
                    ExplorerMenuAction::RedisIndexQuery => open_sql(r::index_query_script(index)),
                    ExplorerMenuAction::RedisIndexExplain => {
                        open_sql(r::index_explain_script(index))
                    }
                    ExplorerMenuAction::RedisIndexProfile => {
                        open_sql(r::index_profile_script(index))
                    }
                    _ => open_sql(r::index_drop_script(index)),
                }
            }
            _ => SchemaTreeEvent::ExplorerActionRequested {
                context: ctx.clone(),
                action: action.clone(),
            },
        },
        // FalkorDB graphs: Open and Statistics run read-only queries at
        // once; Explain, Profile and Delete open for editing and review.
        ExplorerMenuAction::RedisGraphOpen
        | ExplorerMenuAction::RedisGraphExplain
        | ExplorerMenuAction::RedisGraphProfile
        | ExplorerMenuAction::RedisGraphStats
        | ExplorerMenuAction::RedisGraphDelete => {
            use sqlly_intel::graph::engines::falkordb as f;
            let graph = match &ctx.kind {
                NodeKind::RedisGraph { name } => Some(name.clone()),
                NodeKind::RedisGraphLabel { graph, .. } => Some(graph.clone()),
                _ => None,
            };
            let run = |sql: String| SchemaTreeEvent::RunCommandInNewTab {
                sql,
                title: None,
                server_id: ctx.server_id,
                database: ctx.database.clone(),
            };
            match (action, graph) {
                (ExplorerMenuAction::RedisGraphOpen, Some(_)) => {
                    match crate::graph::falkordb::open_command(&ctx.kind) {
                        Some(sql) => run(sql),
                        None => SchemaTreeEvent::ExplorerActionRequested {
                            context: ctx.clone(),
                            action: action.clone(),
                        },
                    }
                }
                (ExplorerMenuAction::RedisGraphStats, Some(g)) => run(f::overview_stats_script(&g)),
                (ExplorerMenuAction::RedisGraphExplain, Some(g)) => open_sql(f::explain_script(&g)),
                (ExplorerMenuAction::RedisGraphProfile, Some(g)) => open_sql(f::profile_script(&g)),
                (ExplorerMenuAction::RedisGraphDelete, Some(g)) => open_sql(f::delete_script(&g)),
                _ => SchemaTreeEvent::ExplorerActionRequested {
                    context: ctx.clone(),
                    action: action.clone(),
                },
            }
        }
        _ => SchemaTreeEvent::ExplorerActionRequested {
            context: ctx.clone(),
            action: action.clone(),
        },
    }
}

/// Depth-first search for a schema object's node among LOADED nodes,
/// returning the id path from root to the match (ancestors first). When
/// `server_id` is set the search is confined to that server's subtree;
/// otherwise the whole forest is searched in order. Name matching is
/// case-insensitive; a `None` schema matches any schema.
pub(crate) fn find_object_path(
    roots: &[TreeNode],
    server_id: Option<Uuid>,
    schema: Option<&str>,
    name: &str,
) -> Option<Vec<String>> {
    pub(crate) fn matches(kind: &NodeKind, want_schema: Option<&str>, want_name: &str) -> bool {
        let (schema, name) = match kind {
            NodeKind::Table { schema, name }
            | NodeKind::View { schema, name }
            | NodeKind::Procedure { schema, name }
            | NodeKind::Function { schema, name }
            | NodeKind::Package { schema, name }
            | NodeKind::MaterializedView { schema, name }
            | NodeKind::ExternalTable { schema, name } => (schema, name),
            _ => return false,
        };
        name.eq_ignore_ascii_case(want_name)
            && want_schema.is_none_or(|s| schema.eq_ignore_ascii_case(s))
    }
    pub(crate) fn walk(
        nodes: &[TreeNode],
        want_schema: Option<&str>,
        want_name: &str,
        path: &mut Vec<String>,
    ) -> bool {
        for node in nodes {
            path.push(node.id.clone());
            if matches(&node.kind, want_schema, want_name)
                || walk(&node.children, want_schema, want_name, path)
            {
                return true;
            }
            path.pop();
        }
        false
    }
    let mut path = Vec::new();
    if let Some(server_id) = server_id {
        pub(crate) fn find_server<'a>(
            nodes: &'a [TreeNode],
            id: Uuid,
            path: &mut Vec<String>,
        ) -> Option<&'a TreeNode> {
            for node in nodes {
                path.push(node.id.clone());
                if matches!(&node.kind, NodeKind::Server { id: sid } if *sid == id) {
                    return Some(node);
                }
                if let Some(found) = find_server(&node.children, id, path) {
                    return Some(found);
                }
                path.pop();
            }
            None
        }
        let server = find_server(roots, server_id, &mut path)?;
        if !walk(&server.children, schema, name, &mut path) {
            return None;
        }
    } else if !walk(roots, schema, name, &mut path) {
        return None;
    }
    Some(path)
}

/// Expand the node with `id` (wherever it sits) so its children render.
pub(crate) fn mutations_allowed(safety: crate::mutation_review::SafetyFeatures) -> bool {
    !safety.selects_only()
}

/// Append the tree's [`MenuEntry`] list to a [`PopupMenu`] under
/// construction. Plain entries become items (disabled where availability
/// gating says so), separators pass through, and submenu entries become real
/// nested popup menus (a disabled submenu collapses to a single disabled
/// item). Activating an item emits the same [`SchemaTreeEvent`] the entry's
/// action maps to via [`action_to_event`], then closes the menu.
pub(crate) fn add_menu_entries(
    mut menu: PopupMenu,
    entries: &[MenuEntry],
    tree: &Entity<SchemaTree>,
    menu_ctx: &ExplorerActionContext,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    for entry in entries {
        match entry {
            MenuEntry::Separator => {
                menu = menu.separator();
            }
            MenuEntry::Action {
                label,
                action,
                enabled,
            } => {
                menu = menu.item(menu_action_item(
                    (*label).into(),
                    action.clone(),
                    *enabled,
                    tree,
                    menu_ctx,
                ));
            }
            // A disabled row carrying a reason ("Install sqlcmd (Microsoft's
            // SQL Server command-line tool) to open a terminal") is a sentence,
            // not a label: wrap it inside the menu instead of letting it run
            // past the menu's edge.
            MenuEntry::ActionOwned {
                label,
                enabled: false,
                ..
            } if wraps_as_reason(label) => {
                menu = menu.item(menu_reason_item(label.clone().into()));
            }
            MenuEntry::ActionOwned {
                label,
                action,
                enabled,
            } => {
                menu = menu.item(menu_action_item(
                    label.clone().into(),
                    action.clone(),
                    *enabled,
                    tree,
                    menu_ctx,
                ));
            }
            MenuEntry::SubmenuOwned {
                label,
                entries,
                enabled,
            } => {
                if !*enabled {
                    menu = menu.item(PopupMenuItem::new(label.clone()).disabled(true));
                } else {
                    let child_entries = entries.clone();
                    let tree = tree.clone();
                    let menu_ctx = menu_ctx.clone();
                    let label = label.clone();
                    menu = menu.submenu(label, window, cx, move |submenu, window, cx| {
                        add_menu_entries(submenu, &child_entries, &tree, &menu_ctx, window, cx)
                    });
                }
            }
        }
    }
    menu
}

/// Widest a wrapped reason row gets (unscaled px): wide enough for a short
/// sentence per line, narrow enough that one hint doesn't stretch the whole
/// menu out to the popup's 500px ceiling.
const MENU_REASON_MAX_WIDTH: f32 = 300.0;

/// Disabled labels longer than this (in characters) are reasons, rendered
/// wrapped by [`menu_reason_item`]; shorter ones stay ordinary items.
const MENU_REASON_MIN_CHARS: usize = 40;

pub(crate) fn wraps_as_reason(label: &str) -> bool {
    label.chars().count() > MENU_REASON_MIN_CHARS
}

/// A disabled menu row whose text wraps within [`MENU_REASON_MAX_WIDTH`].
fn menu_reason_item(label: gpui::SharedString) -> PopupMenuItem {
    use crate::theme::Theme;
    use gpui::{ParentElement as _, Styled as _, div, px};
    PopupMenuItem::element(move |_window, _cx| {
        div()
            .flex_1()
            .min_w_0()
            .max_w(px(Theme::scaled(MENU_REASON_MAX_WIDTH)))
            .py(px(Theme::scaled(3.0)))
            .whitespace_normal()
            .child(label.clone())
    })
    .disabled(true)
}

/// One clickable menu item that maps its action to the same [`SchemaTreeEvent`]
/// the entry would emit and closes the menu — shared by the static-label and
/// owned-label entry forms (template names are runtime data).
fn menu_action_item(
    label: gpui::SharedString,
    action: ExplorerMenuAction,
    enabled: bool,
    tree: &Entity<SchemaTree>,
    menu_ctx: &ExplorerActionContext,
) -> PopupMenuItem {
    let menu_ctx = menu_ctx.clone();
    let tree = tree.clone();
    PopupMenuItem::new(label).disabled(!enabled).on_click(
        move |_ev: &gpui::ClickEvent, _window, app| {
            tree.update(app, |this, cx| {
                if matches!(action, ExplorerMenuAction::ToggleFavorite) {
                    this.toggle_favorite(&menu_ctx, cx);
                    this.close_context_menu(cx);
                    return;
                }
                // The key browser's Load more / Scan more act on the tree's
                // own retained listing; nothing for the app to do.
                if matches!(
                    action,
                    ExplorerMenuAction::RedisLoadMore | ExplorerMenuAction::RedisScanMore
                ) {
                    let scan = matches!(action, ExplorerMenuAction::RedisScanMore);
                    this.redis_extend_listing(&menu_ctx.node_id, scan, cx);
                    this.close_context_menu(cx);
                    return;
                }
                match &action {
                    ExplorerMenuAction::Bulk(bulk) => {
                        this.emit_bulk_action(*bulk, cx);
                        this.close_context_menu(cx);
                        return;
                    }
                    ExplorerMenuAction::PinToGroup { group } => {
                        this.pin_to_group(&menu_ctx, *group, cx);
                        this.close_context_menu(cx);
                        return;
                    }
                    ExplorerMenuAction::NewPinGroup => {
                        if let Some(server_id) = menu_ctx.server_id {
                            cx.emit(SchemaTreeEvent::PromptPinGroupName {
                                server_id,
                                rename: None,
                                pin: this.favorite_for_ctx(&menu_ctx),
                            });
                        }
                        this.close_context_menu(cx);
                        return;
                    }
                    ExplorerMenuAction::RenamePinGroup | ExplorerMenuAction::DeletePinGroup => {
                        if let NodeKind::PinnedFolder { server_id, group } = &menu_ctx.kind {
                            if matches!(action, ExplorerMenuAction::DeletePinGroup) {
                                this.delete_pin_group(*group, cx);
                            } else if let Some(name) = this.pin_group_name(*group) {
                                cx.emit(SchemaTreeEvent::PromptPinGroupName {
                                    server_id: *server_id,
                                    rename: Some((*group, name)),
                                    pin: None,
                                });
                            }
                        }
                        this.close_context_menu(cx);
                        return;
                    }
                    _ => {}
                }
                if let NodeKind::Pinned { index } = &menu_ctx.kind
                    && let Some(server_id) = menu_ctx.server_id
                {
                    match action {
                        ExplorerMenuAction::Unpin => {
                            this.unpin_at(server_id, *index, cx);
                            this.close_context_menu(cx);
                            return;
                        }
                        ExplorerMenuAction::MovePinnedUp => {
                            this.move_pinned_at(server_id, *index, -1, cx);
                            this.close_context_menu(cx);
                            return;
                        }
                        ExplorerMenuAction::MovePinnedDown => {
                            this.move_pinned_at(server_id, *index, 1, cx);
                            this.close_context_menu(cx);
                            return;
                        }
                        _ => {}
                    }
                }
                let db = this.database_type_for(menu_ctx.server_id);
                cx.emit(action_to_event_for(db, &action, &menu_ctx));
                this.close_context_menu(cx);
            });
        },
    )
}
/// Expand the node with `id` (wherever it sits) so its children render.
pub(crate) fn expand_node_by_id(nodes: &mut [TreeNode], id: &str) -> bool {
    for node in nodes {
        if node.id == id {
            node.expanded = true;
            return true;
        }
        if expand_node_by_id(&mut node.children, id) {
            return true;
        }
    }
    false
}

/// The menu for a right-click inside a multi-selection, built from the
/// [`super::bulk_menu`] matrix: a count header, then every action valid for
/// all selected kinds. DROP needs a connection that allows mutations;
/// Maintenance lists the engine's table-scope operations as a submenu.
pub(crate) fn bulk_menu_entries(
    kinds: &[super::BulkObjectKind],
    can_mutate: bool,
    db: DatabaseType,
) -> Vec<MenuEntry> {
    use super::BulkTreeAction as B;
    use super::bulk_menu::ObjectActionId as Id;

    let mut entries = vec![
        MenuEntry::ActionOwned {
            label: crate::localization::format(
                "explorer.schema_render.bulk_selection_count",
                &[("count", &kinds.len().to_string())],
            ),
            action: ExplorerMenuAction::Bulk(B::CopyNames { qualified: false }),
            enabled: false,
        },
        MenuEntry::Separator,
    ];
    for spec in super::bulk_menu::bulk_actions_for(kinds) {
        let label = crate::localization::text(spec.label_key);
        let enabled = !spec.mutates || can_mutate;
        let action = match spec.id {
            Id::SelectTop => B::SelectTop,
            Id::ScriptCreate => B::ScriptCreate,
            Id::ScriptDrop => B::ScriptDrop,
            Id::ExportData => {
                if cfg!(target_arch = "wasm32") {
                    continue;
                }
                B::ExportData
            }
            Id::CopyNames => B::CopyNames { qualified: false },
            Id::CopyQualifiedNames => B::CopyNames { qualified: true },
            Id::HideSchemas => B::HideSchemas,
            Id::Maintenance => {
                let ops = maintenance_dialect(db)
                    .map(|d| (d, ops_for(d, MaintenanceScope::Table)))
                    .filter(|(_, ops)| !ops.is_empty());
                let Some((dialect, ops)) = ops else {
                    continue;
                };
                let children = ops
                    .into_iter()
                    .map(|op| MenuEntry::ActionOwned {
                        label: op
                            .describe(dialect, MaintenanceScope::Table)
                            .map(|t| t.script_label.to_string())
                            .unwrap_or_else(|| {
                                crate::localization::text(
                                    "explorer.schema_tree.maintenance_fallback",
                                )
                            }),
                        action: ExplorerMenuAction::Bulk(B::Maintenance { op }),
                        enabled: true,
                    })
                    .collect();
                entries.push(MenuEntry::SubmenuOwned {
                    label,
                    entries: children,
                    enabled: true,
                });
                continue;
            }
            // Single-only actions never reach the bulk subset.
            _ => continue,
        };
        entries.push(MenuEntry::ActionOwned {
            label,
            action: ExplorerMenuAction::Bulk(action),
            enabled,
        });
    }
    entries
}

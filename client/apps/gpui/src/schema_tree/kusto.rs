//! What the explorer shows under a Kusto database, and its menu entries.
//!
//! Kusto has no views, triggers or user types, and it has kinds of its own:
//! materialized views, external tables and continuous exports. Its objects
//! can carry a folder name, which the listing groups by. Each list comes from
//! one `.show` command and is read by column name.

use std::collections::BTreeMap;

use sqlly_core::ConnectionProfile;
use sqlly_kusto::RawTable;
use sqlly_kusto::schema_script::ObjectKind;
use sqlly_kusto::text::{entity, string_literal};
use sqlly_services::{QueryEvent, QueryExecutor, Services};

use super::load::{
    LoadState, cmp_object_names, escape_id_segment, extract_db_from_id, extract_schema_from_id,
    object_title,
};
use super::menus::{MenuAvailability, MenuEntry, localized_action};
use super::model::{NodeKind, TreeNode};
use super::{ExplorerActionContext, ExplorerMenuAction};

/// Where a menu entry leads in Kusto Studio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KustoStudioPage {
    /// The Schema section, on the object the menu belongs to.
    Object,
    /// The Table Profile section, on the table the menu belongs to.
    Profile,
}

/// Rows one read keeps. Far past any catalog this tree could show.
pub(crate) const LIST_CAP: usize = 50_000;
/// Rows "Select Top" asks an external table or view for.
const TOP_ROWS: usize = 1_000;

/// One command's first result set with every value whole: the shared read
/// path cuts long text, which would cut a function in half. Marked truncated
/// when anything was left out all the same.
pub(crate) async fn read_whole(
    executor: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    command: &str,
) -> Result<RawTable, String> {
    if sqlly_intel::query::safety::kusto::first_non_read(command).is_some() {
        return Err(String::new());
    }
    let mut handle = executor
        .execute_full_values(profile, None, command, 256)
        .await
        .map_err(|e| e.to_string())?;
    let mut table = RawTable::default();
    while let Some(event) = handle.events.recv().await {
        match event {
            QueryEvent::ResultSet { index: 0, columns } => table.columns = columns,
            QueryEvent::Rows { index: 0, rows } => {
                let room = LIST_CAP.saturating_sub(table.rows.len());
                table.truncated |= rows.len() > room;
                table.rows.extend(rows.into_iter().take(room));
            }
            QueryEvent::TruncatedCells { .. }
            | QueryEvent::SpillWindow { .. }
            | QueryEvent::SpillManifest { .. } => {
                table.truncated = true;
            }
            QueryEvent::Error { message } => return Err(message),
            QueryEvent::Cancelled => return Err(String::new()),
            QueryEvent::Completed { .. } => return Ok(table),
            _ => {}
        }
    }
    // The stream ended without saying it completed.
    Err(String::new())
}

/// The object folders of a Kusto database.
pub(crate) fn object_folders(node_id: &str, depth: usize) -> Vec<TreeNode> {
    let folder = |suffix: &str, kind: NodeKind, wording: fn() -> String| {
        let mut node = TreeNode::new(format!("{node_id}:{suffix}"), "", kind, depth);
        node.set_localized_title(wording);
        node
    };
    vec![
        folder("tables", NodeKind::TablesFolder, || {
            crate::localization::text("kusto_studio.tree.tables_folder")
        }),
        folder("matviews", NodeKind::MaterializedViewsFolder, || {
            crate::localization::text("kusto_studio.tree.materialized_views_folder")
        }),
        folder("externaltables", NodeKind::ExternalTablesFolder, || {
            crate::localization::text("kusto_studio.tree.external_tables_folder")
        }),
        folder("prog", NodeKind::ProgrammabilityFolder, || {
            crate::localization::text("kusto_studio.tree.functions_folder")
        }),
        folder("events", NodeKind::EventsFolder, || {
            crate::localization::text("kusto_studio.tree.continuous_exports_folder")
        }),
    ]
}

/// What the tree says next to a database that is not plain read and write,
/// such as a follower of a database on another cluster.
pub(crate) fn access_mode(state: &str) -> Option<String> {
    match state {
        "" | "ONLINE" | "ReadWrite" => None,
        "ReadOnlyFollowing" => Some(crate::localization::text(
            "kusto_studio.tree.database_follower",
        )),
        "ReadOnly" => Some(crate::localization::text(
            "kusto_studio.tree.database_read_only",
        )),
        other => Some(other.to_string()),
    }
}

/// Children of a Kusto node; `None` for a kind the shared loader handles.
pub(crate) async fn load_children(
    services: &Services,
    profile: &ConnectionProfile,
    kind: &NodeKind,
    node_id: &str,
    depth: usize,
) -> Option<Result<Vec<TreeNode>, String>> {
    if let NodeKind::KustoFolder { path } = kind {
        // Built with its parent's listing, so a refresh reads that again.
        let (parent, _) = node_id.rsplit_once(":kf:")?;
        let listed = list_objects(
            services,
            profile,
            &folder_kind(parent)?,
            parent,
            depth.saturating_sub(1),
        )
        .await;
        return Some(listed.map(|nodes| {
            nodes
                .into_iter()
                .find(|node| matches!(&node.kind, NodeKind::KustoFolder { path: p } if p == path))
                .map(|node| node.children)
                .unwrap_or_default()
        }));
    }
    if list_command(kind).is_some() {
        return Some(list_objects(services, profile, kind, node_id, depth).await);
    }
    match kind {
        // Columns only: no indexes, keys, statistics or triggers in Kusto.
        NodeKind::Table { schema, name } => {
            let database = extract_db_from_id(node_id);
            Some(
                services
                    .metadata
                    .list_columns(profile, &database, schema, name)
                    .await
                    .map_err(|e| e.to_string())
                    .map(|columns| {
                        columns
                            .into_iter()
                            .map(|c| column_node(node_id, c.name, c.detail, depth))
                            .collect()
                    }),
            )
        }
        NodeKind::ExternalTable { name, .. } => {
            let command = format!("external_table({}) | getschema", string_literal(name));
            let profile = in_database(profile, node_id);
            Some(
                read_whole(services.queries.as_ref(), &profile, &command)
                    .await
                    .map(|table| {
                        (0..table.rows.len())
                            .filter_map(|row| {
                                let name = table.text(row, &["ColumnName"])?;
                                let data_type = table.text(row, &["ColumnType"]);
                                Some(column_node(node_id, name, data_type, depth))
                            })
                            .collect()
                    }),
            )
        }
        NodeKind::Event { .. } => Some(Ok(Vec::new())),
        _ => None,
    }
}

fn column_node(parent: &str, name: String, detail: Option<String>, depth: usize) -> TreeNode {
    let mut node = TreeNode::new(
        format!("{parent}:c:{}", escape_id_segment(&name)),
        name,
        NodeKind::Column,
        depth,
    );
    node.detail = detail;
    node
}

fn in_database(profile: &ConnectionProfile, node_id: &str) -> ConnectionProfile {
    let mut profile = profile.clone();
    let database = extract_db_from_id(node_id);
    if !database.is_empty() {
        profile.database = Some(database);
    }
    profile
}

/// The object folder a node id names, by [`object_folders`]' suffixes.
fn folder_kind(node_id: &str) -> Option<NodeKind> {
    Some(match node_id.rsplit(':').next()? {
        "tables" => NodeKind::TablesFolder,
        "matviews" => NodeKind::MaterializedViewsFolder,
        "externaltables" => NodeKind::ExternalTablesFolder,
        "prog" => NodeKind::ProgrammabilityFolder,
        "events" => NodeKind::EventsFolder,
        _ => return None,
    })
}

fn list_command(kind: &NodeKind) -> Option<&'static str> {
    Some(match kind {
        NodeKind::TablesFolder => ".show tables",
        NodeKind::MaterializedViewsFolder => ".show materialized-views",
        NodeKind::ExternalTablesFolder => ".show external tables",
        // The bodies can be long, and the tree does not show them.
        NodeKind::ProgrammabilityFolder => ".show functions | project-away Body",
        NodeKind::EventsFolder => ".show continuous-exports",
        _ => return None,
    })
}

async fn list_objects(
    services: &Services,
    profile: &ConnectionProfile,
    kind: &NodeKind,
    node_id: &str,
    depth: usize,
) -> Result<Vec<TreeNode>, String> {
    let command = list_command(kind).unwrap_or_default();
    let profile = in_database(profile, node_id);
    let table = read_whole(services.queries.as_ref(), &profile, command).await?;
    Ok(object_nodes(&table, kind, node_id, depth))
}

/// The rows of one listing as nodes: Kusto folders first, then the objects
/// that have none.
fn object_nodes(
    table: &RawTable,
    folder: &NodeKind,
    folder_id: &str,
    depth: usize,
) -> Vec<TreeNode> {
    let scope = extract_schema_from_id(folder_id);
    // The database stands in for a schema everywhere in the explorer.
    let schema = scope.unwrap_or_else(|| extract_db_from_id(folder_id));
    let mut grouped: BTreeMap<String, Vec<(String, Option<String>)>> = BTreeMap::new();
    for row in 0..table.rows.len() {
        let Some(name) = table.text(row, &["TableName", "Name"]) else {
            continue;
        };
        let path = table.text(row, &["Folder"]).unwrap_or_default();
        grouped
            .entry(path)
            .or_default()
            .push((name, object_detail(table, row, folder)));
    }
    let object = |parent: &str, name: String, detail: Option<String>, depth: usize| {
        let (prefix, kind) = object_kind(folder, &schema, &name);
        let mut node = TreeNode::new(
            format!(
                "{parent}:{prefix}:{}:{}",
                escape_id_segment(&schema),
                escape_id_segment(&name)
            ),
            // No database in front: the row already stands under it.
            object_title("", &name, true),
            kind,
            depth,
        );
        node.detail = detail;
        node
    };
    let mut loose = Vec::new();
    let mut nodes = Vec::new();
    for (path, mut objects) in grouped {
        objects.sort_by(|a, b| cmp_object_names(("", &a.0), ("", &b.0)));
        if path.is_empty() {
            loose = objects;
            continue;
        }
        let id = format!("{folder_id}:kf:{}", escape_id_segment(&path));
        let mut node = TreeNode::new(
            id.clone(),
            object_title("", &path, true),
            NodeKind::KustoFolder { path },
            depth,
        );
        node.children = objects
            .into_iter()
            .map(|(name, detail)| object(&id, name, detail, depth + 1))
            .collect();
        node.load_state = LoadState::Loaded;
        nodes.push(node);
    }
    nodes.sort_by(|a, b| cmp_object_names(("", &a.title), ("", &b.title)));
    nodes.extend(
        loose
            .into_iter()
            .map(|(name, detail)| object(folder_id, name, detail, depth)),
    );
    if table.truncated {
        nodes.push(TreeNode::new(
            format!("{folder_id}:cut"),
            crate::localization::text("kusto_studio.tree.list_cut"),
            NodeKind::Error,
            depth,
        ));
    }
    nodes
}

fn object_kind(folder: &NodeKind, schema: &str, name: &str) -> (&'static str, NodeKind) {
    let (schema, name) = (schema.to_string(), name.to_string());
    match folder {
        NodeKind::MaterializedViewsFolder => ("mv", NodeKind::MaterializedView { schema, name }),
        NodeKind::ExternalTablesFolder => ("xt", NodeKind::ExternalTable { schema, name }),
        NodeKind::ProgrammabilityFolder => ("f", NodeKind::Function { schema, name }),
        NodeKind::EventsFolder => ("ev", NodeKind::Event { schema, name }),
        _ => ("t", NodeKind::Table { schema, name }),
    }
}

/// What a row says next to an object's name: only what needs attention, and
/// where an export writes to.
fn object_detail(table: &RawTable, row: usize, folder: &NodeKind) -> Option<String> {
    match folder {
        NodeKind::MaterializedViewsFolder => {
            if table.boolean(row, &["IsEnabled"]) == Some(false) {
                Some(crate::localization::text("kusto_studio.tree.view_disabled"))
            } else if table.boolean(row, &["IsHealthy"]) == Some(false) {
                Some(crate::localization::text(
                    "kusto_studio.tree.view_unhealthy",
                ))
            } else {
                None
            }
        }
        NodeKind::ExternalTablesFolder => table.text(row, &["TableType"]),
        NodeKind::EventsFolder => {
            if table.boolean(row, &["IsDisabled"]) == Some(true) {
                return Some(crate::localization::text(
                    "kusto_studio.tree.export_disabled",
                ));
            }
            table
                .text(row, &["ExternalTableName"])
                .map(|target| format!("→ {target}"))
        }
        _ => None,
    }
}

// ---- menus -------------------------------------------------------------------

/// The schema object a node stands for.
pub(crate) fn object_of(kind: &NodeKind) -> Option<(ObjectKind, &str)> {
    Some(match kind {
        NodeKind::Table { name, .. } => (ObjectKind::Table, name),
        NodeKind::Function { name, .. } => (ObjectKind::Function, name),
        NodeKind::MaterializedView { name, .. } => (ObjectKind::MaterializedView, name),
        NodeKind::ExternalTable { name, .. } => (ObjectKind::ExternalTable, name),
        NodeKind::Event { name, .. } => (ObjectKind::ContinuousExport, name),
        _ => return None,
    })
}

/// The query behind [`ExplorerMenuAction::KustoRows`].
pub(crate) fn rows_query(kind: &NodeKind) -> Option<String> {
    let source = match kind {
        NodeKind::ExternalTable { name, .. } => {
            format!("external_table({})", string_literal(name))
        }
        NodeKind::MaterializedView { name, .. } => entity(name),
        _ => return None,
    };
    Some(format!("{source}\n| take {TOP_ROWS}"))
}

/// The browser build has no Kusto Studio.
fn studio_entry(
    key: &'static str,
    page: KustoStudioPage,
    availability: &MenuAvailability,
) -> Option<MenuEntry> {
    (!cfg!(target_arch = "wasm32")).then(|| {
        localized_action(
            key,
            ExplorerMenuAction::KustoStudio(page),
            availability.has_connection,
        )
    })
}

/// The whole menu, less Copy, of a kind whose shared menu is SQL that Kusto
/// would refuse (`REFRESH MATERIALIZED VIEW`, `ALTER EVENT`).
pub(crate) fn menu_entries(
    kind: &NodeKind,
    availability: &MenuAvailability,
) -> Option<Vec<MenuEntry>> {
    if !availability.db.is_kql()
        || !matches!(
            kind,
            NodeKind::MaterializedView { .. }
                | NodeKind::ExternalTable { .. }
                | NodeKind::Event { .. }
        )
    {
        return None;
    }
    let mut entries = Vec::new();
    if rows_query(kind).is_some() {
        entries.push(localized_action(
            "kusto_studio.tree.select_top_menu",
            ExplorerMenuAction::KustoRows,
            availability.has_connection,
        ));
    }
    entries.extend(studio_entry(
        "kusto_studio.tree.definition_menu",
        KustoStudioPage::Object,
        availability,
    ));
    Some(entries)
}

/// Kusto Studio entries at the top of the shared table, function and
/// database menus.
pub(crate) fn insert_studio_entries(
    entries: &mut Vec<MenuEntry>,
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) {
    if !availability.db.is_kql() {
        return;
    }
    let mut added = Vec::new();
    match &ctx.kind {
        NodeKind::Table { .. } => {
            added.extend(studio_entry(
                "kusto_studio.tree.table_profile_menu",
                KustoStudioPage::Profile,
                availability,
            ));
            added.extend(studio_entry(
                "kusto_studio.tree.table_definition_menu",
                KustoStudioPage::Object,
                availability,
            ));
        }
        NodeKind::Function { .. } => added.extend(studio_entry(
            "kusto_studio.tree.function_definition_menu",
            KustoStudioPage::Object,
            availability,
        )),
        NodeKind::Database(_) => added.extend(studio_entry(
            "kusto_studio.tree.database_schema_menu",
            KustoStudioPage::Object,
            availability,
        )),
        _ => return,
    }
    // After the first group, so the entry people reach for first stays put.
    let at = entries
        .iter()
        .position(|entry| matches!(entry, MenuEntry::Separator))
        .unwrap_or(entries.len());
    entries.splice(at..at, added);
}

// ---- handing an object to the studio -----------------------------------------

/// The object the explorer last sent to Kusto Studio. The section that shows
/// it takes it, whether it is already open or is about to be built.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StudioTarget {
    pub profile: uuid::Uuid,
    pub database: String,
    pub page: KustoStudioPage,
    pub kind: ObjectKind,
    pub name: String,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(crate) struct PendingStudioTarget(pub Option<StudioTarget>);

#[cfg(not(target_arch = "wasm32"))]
impl gpui::Global for PendingStudioTarget {}

/// Takes the pending target when it is for this connection, database and
/// page.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn take_studio_target(
    profile: &ConnectionProfile,
    page: KustoStudioPage,
    cx: &mut gpui::App,
) -> Option<StudioTarget> {
    let database = profile.database.as_deref().unwrap_or_default();
    let mine = cx
        .try_global::<PendingStudioTarget>()?
        .0
        .as_ref()
        .is_some_and(|t| t.profile == profile.id.0 && t.database == database && t.page == page);
    if !mine {
        return None;
    }
    cx.global_mut::<PendingStudioTarget>().0.take()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLES: &str = "srv:1:db:Tele%3Ametry:tables";

    fn titles(nodes: &[TreeNode]) -> Vec<&str> {
        nodes.iter().map(|n| n.title.as_str()).collect()
    }

    #[test]
    fn objects_group_by_their_kusto_folder() {
        let table = RawTable::from_text(
            &["TableName", "DatabaseName", "Folder", "DocString"],
            &[
                &["zeta", "d", "", ""],
                &["Alpha", "d", "", ""],
                &["Raw", "d", "In:gest/Bronze", ""],
                &["Odd", "d", "In:gest/Bronze", ""],
            ],
        );
        let nodes = object_nodes(&table, &NodeKind::TablesFolder, TABLES, 3);
        assert_eq!(titles(&nodes), ["In:gest/Bronze", "Alpha", "zeta"]);
        let folder = &nodes[0];
        assert!(matches!(folder.load_state, LoadState::Loaded));
        assert_eq!(folder.children.len(), 2);
        assert_eq!(folder.children[0].depth, folder.depth + 1);
        // Everything below still knows its database.
        assert_eq!(extract_db_from_id(&folder.children[0].id), "Tele:metry");
        let (parent, _) = folder.id.rsplit_once(":kf:").expect("folder id");
        assert_eq!(parent, TABLES);
        assert!(matches!(folder_kind(parent), Some(NodeKind::TablesFolder)));
    }

    #[test]
    fn only_a_database_with_another_access_mode_is_labelled() {
        assert_eq!(access_mode("ONLINE"), None);
        assert_eq!(access_mode(""), None);
        assert!(access_mode("ReadOnlyFollowing").is_some());
        // A mode this app does not know is shown as the cluster names it.
        assert_eq!(
            access_mode("ReadWriteEphemeral").as_deref(),
            Some("ReadWriteEphemeral")
        );
    }

    #[test]
    fn a_cut_listing_says_so() {
        let mut table = RawTable::from_text(&["Name"], &[&["F"]]);
        table.truncated = true;
        let nodes = object_nodes(&table, &NodeKind::ProgrammabilityFolder, "x:prog", 1);
        assert!(matches!(nodes[0].kind, NodeKind::Function { .. }));
        assert!(matches!(nodes[1].kind, NodeKind::Error));
    }

    #[test]
    fn external_rows_are_read_through_external_table() {
        let external = NodeKind::ExternalTable {
            schema: "d".into(),
            name: "it's".into(),
        };
        assert_eq!(
            rows_query(&external).as_deref(),
            Some("external_table('it\\'s')\n| take 1000")
        );
        assert!(rows_query(&NodeKind::TablesFolder).is_none());
    }

    #[test]
    fn every_folder_lists_with_a_read() {
        for folder in object_folders("srv:1:db:d", 2) {
            let command = list_command(&folder.kind).expect("a listing");
            assert!(
                sqlly_intel::query::safety::kusto::first_non_read(command).is_none(),
                "{command}"
            );
            let kind = folder_kind(&folder.id).expect("a folder id");
            assert_eq!(list_command(&kind), Some(command));
        }
    }
}

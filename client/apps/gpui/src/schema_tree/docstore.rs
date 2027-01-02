//! Explorer rows of a document store: databases, then the collections,
//! tables or indexes in them, in the store's own words.

use sqlly_core::ConnectionProfile;
use sqlly_lang::docstore::CatalogRequest;
use sqlly_services::Services;

use super::load::{escape_id_segment, extract_db_from_id, unescape_id_segment};
use super::menus::{ExplorerMenuAction, MenuAvailability, MenuEntry, copy_name_only_entries};
use super::{ExplorerActionContext, NodeKind, TreeNode};

/// Rows one level of the tree shows.
const MAX_ROWS: usize = 10_000;

pub(crate) async fn load_children(
    services: &Services,
    profile: &ConnectionProfile,
    kind: &NodeKind,
    node_id: &str,
    child_depth: usize,
) -> Result<Vec<TreeNode>, String> {
    let parent = match kind {
        NodeKind::Server { .. } => None,
        NodeKind::Database(name) => Some(name.clone()),
        NodeKind::StoreContainer { name, .. } => Some(name.clone()),
        _ => return Ok(Vec::new()),
    };
    let top = parent.is_none();
    let request = CatalogRequest::Containers { parent }.text();
    let outcome =
        crate::tool_dialog::execute_collect_with_cap(services, profile, &request, MAX_ROWS).await;
    if let Some(error) = outcome.error {
        return Err(error);
    }
    let Some(set) = outcome.sets.first() else {
        return Ok(Vec::new());
    };
    Ok(set
        .rows
        .iter()
        .filter_map(|row| {
            let text = |at: usize| match row.get(at) {
                Some(sqlly_core::CellValue::String(text)) => Some(text.clone()),
                _ => None,
            };
            Some(node(node_id, child_depth, top, text(0)?, text(1)?))
        })
        .collect())
}

fn node(parent_id: &str, depth: usize, top: bool, name: String, kind: String) -> TreeNode {
    let segment = escape_id_segment(&name);
    if top && holds_containers(&kind) {
        return TreeNode::new(
            format!("{parent_id}:db:{segment}"),
            name.clone(),
            NodeKind::Database(name),
            depth,
        );
    }
    let mut node = TreeNode::new(
        format!("{parent_id}:store:{segment}"),
        name.clone(),
        NodeKind::StoreContainer {
            name,
            // Pinecone: an index holds namespaces.
            expandable: top && kind.eq_ignore_ascii_case("index"),
        },
        depth,
    );
    node.detail = Some(kind);
    node
}

/// The database a row is in, or the index a namespace is in.
pub(crate) fn parent_of(id: &str) -> Option<String> {
    let database = extract_db_from_id(id);
    if !database.is_empty() {
        return Some(database);
    }
    let (above, _) = id.rsplit_once(":store:")?;
    let (_, parent) = above.rsplit_once(":store:")?;
    Some(unescape_id_segment(parent))
}

fn holds_containers(kind: &str) -> bool {
    kind.eq_ignore_ascii_case("database") || kind.eq_ignore_ascii_case("keyspace")
}

pub(crate) fn menu_entries(
    ctx: &ExplorerActionContext,
    availability: &MenuAvailability,
) -> Vec<MenuEntry> {
    let action = |key, action, enabled| MenuEntry::ActionOwned {
        label: crate::localization::text(key),
        action,
        enabled,
    };
    let connected = availability.has_connection;
    let mut entries = copy_name_only_entries();
    match &ctx.kind {
        NodeKind::Database(_) => entries.push(action(
            "explorer.menus.redis_database_new_query",
            ExplorerMenuAction::NewQuery,
            connected,
        )),
        NodeKind::StoreContainer { name, .. } => {
            if sqlly_lang::docstore::browse_statement(availability.db, None, name, true).is_some() {
                entries.push(action(
                    "workbench.documents.menu_browse",
                    ExplorerMenuAction::StoreBrowse,
                    connected,
                ));
            }
        }
        _ => {
            entries.pop();
            return entries;
        }
    }
    // The workbench tabs are not part of the browser build.
    #[cfg(not(target_arch = "wasm32"))]
    entries.push(action(
        "workbench.documents.menu_open",
        ExplorerMenuAction::StoreDocuments,
        connected,
    ));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_databases_and_keyspaces_are_database_rows() {
        let row = |top, kind: &str| node("s", 1, top, "a:b".into(), kind.into()).kind;
        assert!(matches!(row(true, "database"), NodeKind::Database(_)));
        assert!(matches!(row(true, "keyspace"), NodeKind::Database(_)));
        for (top, kind, expandable) in [
            (true, "table", false),
            (true, "index", true),
            (false, "index", false),
            (false, "collection", false),
        ] {
            match row(top, kind) {
                NodeKind::StoreContainer { expandable: is, .. } => {
                    assert_eq!(is, expandable, "{kind}")
                }
                other => panic!("{kind}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_row_id_still_names_its_database() {
        let db = node("srv", 1, true, "a:b".into(), "database".into());
        let inside = node(&db.id, 2, false, "c".into(), "collection".into());
        assert_eq!(extract_db_from_id(&inside.id), "a:b");
        assert_eq!(parent_of(&inside.id).as_deref(), Some("a:b"));
        let index = node("srv", 1, true, "i:1".into(), "index".into());
        let space = node(&index.id, 2, false, "n".into(), "namespace".into());
        assert_eq!(parent_of(&index.id), None);
        assert_eq!(parent_of(&space.id).as_deref(), Some("i:1"));
    }
}

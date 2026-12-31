//! Finding Fabric items and the right way to connect to them: the OneLake
//! catalog search, the endpoints Fabric publishes for an item, warehouse
//! snapshots, domains, host names, token audiences and connection errors.
//!
//! Everything here reads. Nothing connects to a SQL or KQL endpoint.

pub mod access;
pub mod audience;
pub mod catalog;
pub mod diagnose;
pub mod host;
pub mod onelake_endpoints;
pub mod report;
pub mod sample;
pub mod snapshots;
pub mod workspaces;

use crate::model::ResourceKey;

/// The SQLLY link that opens Fabric Studio on a workspace or one of its
/// items. It carries IDs only; SQLLY asks before opening it and never signs
/// in, connects or runs anything because of it.
pub fn sqlly_link(workspace_id: &str, item_id: Option<&str>) -> String {
    let mut link = format!(
        "sqlly://fabric?workspace={}",
        crate::rest::encode_path_segment(workspace_id)
    );
    if let Some(item) = item_id {
        link.push_str("&item=");
        link.push_str(&crate::rest::encode_path_segment(item));
    }
    link
}

/// [`sqlly_link`] for an item.
pub fn sqlly_item_link(key: &ResourceKey) -> String {
    sqlly_link(&key.workspace_id, Some(&key.item_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_carry_ids_only() {
        let key = ResourceKey {
            workspace_id: "ws-1".into(),
            item_id: "a b&c".into(),
        };
        assert_eq!(
            sqlly_item_link(&key),
            "sqlly://fabric?workspace=ws-1&item=a%20b%26c"
        );
        assert_eq!(sqlly_link("ws-1", None), "sqlly://fabric?workspace=ws-1");
    }
}

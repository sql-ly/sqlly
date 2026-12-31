//! The Fabric MCP servers a tenant offers, by documented endpoint.
//!
//! Sources (read 2026-12-27):
//! <https://learn.microsoft.com/en-us/rest/api/fabric/articles/mcp-servers/fabric-mcp-servers-list>,
//! <https://learn.microsoft.com/en-us/fabric/data-warehouse/data-warehouse-mcp-server>,
//! <https://learn.microsoft.com/en-us/fabric/real-time-intelligence/mcp-remote-eventhouse>,
//! <https://learn.microsoft.com/en-us/fabric/data-science/data-agent-mcp-server>.

use super::approval::shown_text;
use crate::model::{Inventory, Item, ItemType, ResourceKey};
use crate::rest::{FABRIC_API_BASE, https_authority, is_trusted_api_url};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerKind {
    Core,
    Warehouse,
    Eventhouse,
    DataAgent,
}

impl ServerKind {
    /// Stable name for the CLI and JSON output.
    pub fn id(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Warehouse => "warehouse",
            Self::Eventhouse => "eventhouse",
            Self::DataAgent => "data-agent",
        }
    }

    /// Whether Microsoft's page for this server calls it a preview.
    pub fn is_preview(self) -> bool {
        self == Self::Eventhouse
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServer {
    pub kind: ServerKind,
    /// The item's name; empty for the tenant-wide Core server.
    pub item_name: String,
    pub workspace_name: String,
    pub item: Option<ResourceKey>,
    pub url: String,
}

impl McpServer {
    pub fn core() -> Self {
        Self {
            kind: ServerKind::Core,
            item_name: String::new(),
            workspace_name: String::new(),
            item: None,
            url: format!("{FABRIC_API_BASE}/mcp/core"),
        }
    }

    /// The server of one item. `None` when the item has no MCP endpoint or
    /// an ID is not a UUID, so no other text can shape the URL.
    pub fn for_item(item: &Item, workspace_name: &str) -> Option<Self> {
        let (ws, id) = (&item.key.workspace_id, &item.key.item_id);
        if !is_uuid(ws) || !is_uuid(id) {
            return None;
        }
        let (kind, path) = match &item.item_type {
            ItemType::Other(t) if t == super::data_agents::ITEM_TYPE => (
                ServerKind::DataAgent,
                format!("workspaces/{ws}/dataagents/{id}/agent"),
            ),
            other => match other.api_name() {
                "Warehouse" | "SQLEndpoint" => (
                    ServerKind::Warehouse,
                    format!("dataPlane/workspaces/{ws}/items/{id}/sqlEndpoint"),
                ),
                "KQLDatabase" => (
                    ServerKind::Eventhouse,
                    format!("dataPlane/workspaces/{ws}/items/{id}/kqlEndpoint"),
                ),
                _ => return None,
            },
        };
        Some(Self {
            kind,
            // Whoever named the item must not shape what an approval says.
            item_name: shown_text(&item.display_name),
            workspace_name: shown_text(workspace_name),
            item: Some(item.key.clone()),
            url: format!("{FABRIC_API_BASE}/mcp/{path}"),
        })
    }

    /// `Core`, or the item and workspace: what an approval names.
    pub fn label(&self) -> String {
        match self.kind {
            ServerKind::Core => "Fabric Core".to_string(),
            // Listing one workspace does not read its name.
            _ if self.workspace_name.is_empty() => self.item_name.clone(),
            _ => format!("{} ({})", self.item_name, self.workspace_name),
        }
    }
}

/// Every server of the tenant, Core first, then by kind and name.
pub fn servers(inventory: &Inventory) -> Vec<McpServer> {
    let mut found: Vec<McpServer> = inventory
        .items
        .iter()
        .filter_map(|item| {
            let workspace = inventory
                .workspace(&item.key.workspace_id)
                .map_or("", |w| w.display_name.as_str());
            McpServer::for_item(item, workspace)
        })
        .collect();
    found.sort_by(|a, b| {
        (a.kind.id(), &a.item_name, &a.workspace_name).cmp(&(
            b.kind.id(),
            &b.item_name,
            &b.workspace_name,
        ))
    });
    found.insert(0, McpServer::core());
    found
}

pub fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// True only for a plain path under Fabric's MCP root on the Fabric API
/// host. A token is never sent to anything else.
pub fn is_mcp_url(url: &str) -> bool {
    is_trusted_api_url(url)
        && https_authority(url).is_some_and(|(_, path)| {
            path.strip_prefix("/v1/mcp/").is_some_and(|rest| {
                !rest.is_empty()
                    && !rest.contains("..")
                    && rest
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '/' | '_'))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: &str = "4f1c2a7e-9b3d-4e6a-8c21-5d7f0b9a3e14";
    const ID: &str = "1a2b3c4d-0004-4a1b-8c2d-3e4f5a6b7c04";

    fn item(api_type: &str, id: &str) -> Item {
        Item {
            key: ResourceKey {
                workspace_id: WS.into(),
                item_id: id.into(),
            },
            item_type: ItemType::from_api(api_type),
            display_name: "Sales".into(),
            description: None,
            folder_id: None,
        }
    }

    #[test]
    fn each_kind_gets_its_documented_endpoint() {
        let url = |t| McpServer::for_item(&item(t, ID), "Dev").map(|s| s.url);
        let base = "https://api.fabric.microsoft.com/v1/mcp";
        assert_eq!(McpServer::core().url, format!("{base}/core"));
        assert_eq!(
            url("Warehouse").unwrap(),
            format!("{base}/dataPlane/workspaces/{WS}/items/{ID}/sqlEndpoint")
        );
        assert_eq!(
            url("KQLDatabase").unwrap(),
            format!("{base}/dataPlane/workspaces/{WS}/items/{ID}/kqlEndpoint")
        );
        assert_eq!(
            url("DataAgent").unwrap(),
            format!("{base}/workspaces/{WS}/dataagents/{ID}/agent")
        );
        assert_eq!(url("Notebook"), None);
        for t in ["Warehouse", "SQLEndpoint", "KQLDatabase", "DataAgent"] {
            assert!(is_mcp_url(&url(t).unwrap()), "{t}");
        }
    }

    #[test]
    fn an_approval_shows_no_hidden_characters_of_a_name() {
        let mut item = item("Warehouse", ID);
        item.display_name = "Dev\u{202e}dorP".into();
        let server = McpServer::for_item(&item, "W\u{200b}S").unwrap();
        assert_eq!(server.label(), "DevdorP (WS)");
    }

    #[test]
    fn an_id_that_is_not_a_uuid_makes_no_url() {
        assert!(McpServer::for_item(&item("Warehouse", "../../core"), "Dev").is_none());
    }

    #[test]
    fn tokens_go_only_to_the_mcp_root() {
        for bad in [
            "http://api.fabric.microsoft.com/v1/mcp/core",
            "https://api.fabric.microsoft.com.evil.example/v1/mcp/core",
            "https://user@api.fabric.microsoft.com/v1/mcp/core",
            "https://api.fabric.microsoft.com/v1/workspaces",
            "https://api.fabric.microsoft.com/v1/mcp/../workspaces",
            "https://api.fabric.microsoft.com/v1/mcp/core?x=1",
            "https://api.fabric.microsoft.com/v1/mcp/%2e%2e/workspaces",
            "https://api.fabric.microsoft.com/v1/mcp/",
        ] {
            assert!(!is_mcp_url(bad), "{bad}");
        }
    }
}

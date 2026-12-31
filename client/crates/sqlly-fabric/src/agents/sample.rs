//! The agents section of the Larkspur sample tenant: two data agents, tool
//! lists shaped like the real servers' and scripted answers. Nothing is sent.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

use super::data_agents::ITEM_TYPE;
use super::mcp::{ToolAnswer, ToolList};
use super::mcp_wire::McpTool;
use super::servers::ServerKind;
use crate::definition::{RawDefinition, RawPart};
use crate::model::{Inventory, Item, ItemType, ResourceKey};
use crate::sample::{WS_FINANCE, WS_PROD};

const SALES_AGENT: &str = "7d6c5b4a-0301-4e2f-9a8b-7c6d5e4f3a01";
const FINANCE_AGENT: &str = "7d6c5b4a-0302-4e2f-9a8b-7c6d5e4f3a02";

/// The sample tenant's inventory with its data agents, which the shared
/// sample does not have.
pub fn with_agents(inventory: &Inventory) -> Inventory {
    let mut inventory = inventory.clone();
    for (ws, id, name, description) in [
        (
            WS_PROD,
            SALES_AGENT,
            "Sales Assistant",
            "Answers questions about orders and customers",
        ),
        (
            WS_FINANCE,
            FINANCE_AGENT,
            "Budget Assistant",
            "Draft, not shared yet",
        ),
    ] {
        let key = ResourceKey {
            workspace_id: ws.into(),
            item_id: id.into(),
        };
        if inventory.item(&key).is_none() {
            inventory.items.push(Item {
                key,
                item_type: ItemType::Other(ITEM_TYPE.into()),
                display_name: name.into(),
                description: Some(description.into()),
                folder_id: None,
            });
        }
    }
    inventory
}

/// A sample agent's definition. Only the sales agent is published.
pub fn definition(key: &ResourceKey) -> Option<RawDefinition> {
    let part = |path: &str, body: serde_json::Value| RawPart {
        path: path.into(),
        payload: STANDARD.encode(body.to_string()),
        payload_type: "InlineBase64".into(),
    };
    let source = |name: &str, kind: &str, tables: &[&str]| {
        json!({
            "displayName": name,
            "type": kind,
            "dataSourceInstructions": "Amounts are in US dollars.",
            "elements": [{
                "display_name": "dbo", "type": "schema", "is_selected": true,
                "children": tables.iter().map(|t| json!({
                    "display_name": t, "type": "table", "is_selected": true
                })).collect::<Vec<_>>()
            }]
        })
    };
    let parts = match key.item_id.as_str() {
        SALES_AGENT => vec![
            part(
                "Files/Config/publish_info.json",
                json!({"description": "Ask about orders, customers and regions."}),
            ),
            part(
                "Files/Config/published/stage_config.json",
                json!({"aiInstructions": "Use the gold tables. Say which period an answer covers."}),
            ),
            part(
                "Files/Config/published/lakehouse_tables-GoldLakehouse/datasource.json",
                source(
                    "GoldLakehouse",
                    "lakehouse_tables",
                    &["orders", "customers", "regions"],
                ),
            ),
            part(
                "Files/Config/published/lakehouse_tables-GoldLakehouse/fewshots.json",
                json!({"fewShots": [{
                    "id": "1",
                    "question": "How many orders last week?",
                    "query": "SELECT COUNT(*) FROM dbo.orders WHERE OrderTs >= DATEADD(day, -7, SYSUTCDATETIME())"
                }]}),
            ),
        ],
        FINANCE_AGENT => vec![
            part(
                "Files/Config/draft/stage_config.json",
                json!({"aiInstructions": "Compare actuals with the approved budget."}),
            ),
            part(
                "Files/Config/draft/data_warehouse-Finance/datasource.json",
                source("Finance", "data_warehouse", &["budget", "actuals"]),
            ),
        ],
        _ => return None,
    };
    Some(RawDefinition {
        format: None,
        parts,
    })
}

pub fn tools(kind: ServerKind) -> ToolList {
    let text_tool = |name: &str, description: &str, argument: &str, reads: bool| {
        json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": { argument: {"type": "string"} },
                "required": [argument]
            },
            "annotations": {"readOnlyHint": reads}
        })
    };
    let tools = match kind {
        ServerKind::Core => vec![
            json!({"name": "list_workspaces", "description": "List workspaces the caller can see.",
                "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": true}}),
            text_tool("search_catalog", "Search items by name.", "query", true),
            text_tool("delete_item", "Delete an item.", "itemId", false),
        ],
        ServerKind::Warehouse => vec![text_tool(
            "executeSQL",
            "Run T-SQL on this warehouse or SQL analytics endpoint.",
            "query",
            false,
        )],
        ServerKind::Eventhouse => vec![text_tool(
            "execute_query",
            "Run a KQL query on this database.",
            "query",
            true,
        )],
        ServerKind::DataAgent => vec![text_tool(
            "ask_data_agent",
            "Ask this data agent a question.",
            "userQuestion",
            true,
        )],
    };
    ToolList {
        tools: tools.iter().filter_map(McpTool::parse).collect(),
        dropped: 0,
        cut: false,
    }
}

/// The scripted answer, which says that it is one.
pub fn answer(kind: ServerKind) -> ToolAnswer {
    let text = match kind {
        ServerKind::DataAgent => {
            "Sample answer: 1,284 orders were placed last week, 6% more than the week before.\n\n```sql\nSELECT COUNT(*) FROM dbo.orders WHERE OrderTs >= DATEADD(day, -7, SYSUTCDATETIME())\n```"
        }
        _ => "Sample answer: nothing was sent to Fabric.",
    };
    ToolAnswer {
        text: text.into(),
        is_error: false,
        omitted: 0,
        cut: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::data_agents::{data_agents, question_call, summarize};
    use crate::agents::servers::servers;
    use crate::definition::decode_definition;
    use crate::sample::sample_tenant;

    #[test]
    fn every_kind_of_server_has_tools_in_the_sample() {
        let inventory = with_agents(&sample_tenant(chrono::Utc::now()).inventory);
        let all = servers(&inventory);
        for kind in [
            ServerKind::Core,
            ServerKind::Warehouse,
            ServerKind::Eventhouse,
            ServerKind::DataAgent,
        ] {
            assert!(all.iter().any(|s| s.kind == kind), "{kind:?}");
            assert!(!tools(kind).tools.is_empty());
        }
        assert!(question_call(&tools(ServerKind::DataAgent).tools, "x").is_some());
    }

    #[test]
    fn the_sample_has_a_published_and_a_draft_agent() {
        let inventory = with_agents(&sample_tenant(chrono::Utc::now()).inventory);
        let states: Vec<bool> = data_agents(&inventory)
            .into_iter()
            .map(|a| {
                let raw = definition(&a.key).unwrap();
                let summary = summarize(&decode_definition(&raw, 1 << 20));
                assert_eq!(summary.sources.len(), 1);
                summary.published
            })
            .collect();
        assert_eq!(states, [false, true]);
    }
}

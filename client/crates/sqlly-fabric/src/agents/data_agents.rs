//! Fabric data agents: which exist, what they can read, and whether they
//! are published.
//!
//! Definition parts:
//! <https://learn.microsoft.com/en-us/rest/api/fabric/articles/item-management/definitions/data-agent-definition>.

use serde_json::{Map, Value};

use super::approval::shown_text;
use super::mcp_wire::McpTool;
use crate::definition::DecodedDefinition;
use crate::model::{Inventory, Item, ItemType};

/// The item type in the Fabric REST API's `ItemType` list.
pub const ITEM_TYPE: &str = "DataAgent";

const DRAFT: &str = "Files/Config/draft/";
const PUBLISHED: &str = "Files/Config/published/";
const PUBLISH_INFO: &str = "Files/Config/publish_info.json";
const MAX_ELEMENT_DEPTH: usize = 16;

pub fn is_data_agent(item: &Item) -> bool {
    matches!(&item.item_type, ItemType::Other(t) if t == ITEM_TYPE)
}

/// The tenant's data agents by name.
pub fn data_agents(inventory: &Inventory) -> Vec<&Item> {
    let mut agents: Vec<&Item> = inventory
        .items
        .iter()
        .filter(|i| is_data_agent(i))
        .collect();
    agents.sort_by(|a, b| {
        (&a.display_name, &a.key.workspace_id, &a.key.item_id).cmp(&(
            &b.display_name,
            &b.key.workspace_id,
            &b.key.item_id,
        ))
    });
    agents
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSource {
    pub name: String,
    /// The service's type name, such as `data_warehouse` or `kusto`.
    pub source_type: String,
    /// Tables and other objects the agent may use, as `schema.table`.
    pub selected: Vec<String>,
    pub instructions: String,
    pub example_queries: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSummary {
    pub published: bool,
    /// What the publisher wrote for callers.
    pub description: String,
    pub instructions: String,
    pub sources: Vec<AgentSource>,
    /// Parts of the definition that could not be read. A published agent
    /// whose published stage is missing counts as one: the draft is shown.
    pub unreadable: usize,
}

/// Reads a data agent's definition. A published agent is described by what
/// was published, since that is what answers; any other by its draft.
pub fn summarize(definition: &DecodedDefinition) -> AgentSummary {
    let mut unreadable = definition.rejected.len();
    let mut json = |path: &str| -> Option<Value> {
        let part = definition.parts.iter().find(|p| p.path == path)?;
        let parsed = part
            .text
            .as_deref()
            .and_then(|t| serde_json::from_str(t.trim_start_matches('\u{feff}')).ok());
        if parsed.is_none() {
            unreadable += 1;
        }
        parsed
    };
    let published = definition.parts.iter().any(|p| p.path == PUBLISH_INFO);
    let info = json(PUBLISH_INFO);
    let has_published_stage = definition
        .parts
        .iter()
        .any(|p| p.path.starts_with(PUBLISHED));
    let root = if published && has_published_stage {
        PUBLISHED
    } else {
        DRAFT
    };
    let stage = json(&format!("{root}stage_config.json"));
    let mut folders: Vec<&str> = definition
        .parts
        .iter()
        .filter_map(|p| p.path.strip_prefix(root)?.strip_suffix("/datasource.json"))
        .collect();
    folders.sort_unstable();
    let sources = folders
        .into_iter()
        .filter_map(|folder| {
            let source = json(&format!("{root}{folder}/datasource.json"))?;
            let shots = json(&format!("{root}{folder}/fewshots.json"));
            let mut selected = Vec::new();
            selected_elements(source.get("elements"), "", 0, &mut selected);
            Some(AgentSource {
                name: text(&source, "displayName"),
                source_type: text(&source, "type"),
                selected,
                instructions: text(&source, "dataSourceInstructions"),
                example_queries: shots
                    .as_ref()
                    .and_then(|s| s.get("fewShots"))
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
            })
        })
        .collect();
    AgentSummary {
        published,
        description: info
            .as_ref()
            .map(|i| text(i, "description"))
            .unwrap_or_default(),
        instructions: stage
            .as_ref()
            .map(|s| text(s, "aiInstructions"))
            .unwrap_or_default(),
        sources,
        unreadable: unreadable + usize::from(published && !has_published_stage),
    }
}

fn text(v: &Value, key: &str) -> String {
    shown_text(v.get(key).and_then(Value::as_str).unwrap_or(""))
}

/// Names of the selected leaves, below their selected parents.
fn selected_elements(elements: Option<&Value>, prefix: &str, depth: usize, out: &mut Vec<String>) {
    if depth > MAX_ELEMENT_DEPTH {
        return;
    }
    for element in elements.and_then(Value::as_array).into_iter().flatten() {
        let name = text(element, "display_name");
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}.{name}")
        };
        let is_column = element
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.to_ascii_lowercase().contains("column"));
        if is_column {
            continue;
        }
        let children = element.get("children").filter(|c| {
            c.as_array().is_some_and(|list| {
                list.iter().any(|c| {
                    c.get("type")
                        .and_then(Value::as_str)
                        .is_none_or(|t| !t.to_ascii_lowercase().contains("column"))
                })
            })
        });
        match children {
            Some(_) => selected_elements(children, &path, depth + 1, out),
            None if element.get("is_selected").and_then(Value::as_bool) == Some(true) => {
                out.push(path);
            }
            None => {}
        }
    }
}

/// The tool a data agent's server offers and the arguments that carry
/// `question`. Neither name is documented, so both come from the tool list;
/// `None` when it is not one tool with one text argument.
pub fn question_call(tools: &[McpTool], question: &str) -> Option<(McpTool, Map<String, Value>)> {
    let [tool] = tools else {
        return None;
    };
    let mut arguments = Map::new();
    arguments.insert(tool.sole_text_argument()?, Value::String(question.into()));
    Some((tool.clone(), arguments))
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;

    use super::*;
    use crate::definition::{RawDefinition, RawPart, decode_definition};

    fn definition(parts: &[(&str, &str)]) -> DecodedDefinition {
        let raw = RawDefinition {
            format: None,
            parts: parts
                .iter()
                .map(|(path, body)| RawPart {
                    path: path.to_string(),
                    payload: STANDARD.encode(body),
                    payload_type: "InlineBase64".into(),
                })
                .collect(),
        };
        decode_definition(&raw, 1 << 20)
    }

    const SOURCE: &str = r#"{"displayName":"Sales","type":"data_warehouse","dataSourceInstructions":"Use net","elements":[
        {"display_name":"dbo","type":"schema","is_selected":true,"children":[
            {"display_name":"orders","type":"table","is_selected":true,"children":[{"display_name":"id","type":"column","is_selected":true}]},
            {"display_name":"salaries","type":"table","is_selected":false}]}]}"#;

    #[test]
    fn a_published_agent_is_described_by_what_was_published() {
        let s = summarize(&definition(&[
            (
                "Files/Config/publish_info.json",
                r#"{"description":"Ask about sales"}"#,
            ),
            (
                "Files/Config/draft/stage_config.json",
                r#"{"aiInstructions":"draft"}"#,
            ),
            (
                "Files/Config/published/stage_config.json",
                r#"{"aiInstructions":"live"}"#,
            ),
            (
                "Files/Config/published/data_warehouse-Sales/datasource.json",
                SOURCE,
            ),
            (
                "Files/Config/published/data_warehouse-Sales/fewshots.json",
                r#"{"fewShots":[{"id":"1"},{"id":"2"}]}"#,
            ),
        ]));
        assert!(s.published);
        assert_eq!(
            (s.description.as_str(), s.instructions.as_str()),
            ("Ask about sales", "live")
        );
        assert_eq!(s.sources.len(), 1);
        assert_eq!(s.sources[0].selected, ["dbo.orders"]);
        assert_eq!(s.sources[0].example_queries, 2);
        assert_eq!(s.unreadable, 0);
    }

    #[test]
    fn a_draft_is_not_published_and_a_broken_part_is_counted() {
        let s = summarize(&definition(&[
            ("Files/Config/draft/stage_config.json", "{"),
            (
                "Files/Config/draft/data_warehouse-Sales/datasource.json",
                SOURCE,
            ),
        ]));
        assert!(!s.published);
        assert_eq!(s.unreadable, 1);
        assert_eq!(s.sources.len(), 1);
    }

    #[test]
    fn a_draft_shown_for_a_published_agent_is_not_passed_off_as_whole() {
        let s = summarize(&definition(&[
            ("Files/Config/publish_info.json", "{}"),
            (
                "Files/Config/draft/stage_config.json",
                r#"{"aiInstructions":"draft"}"#,
            ),
        ]));
        assert!(s.published);
        assert_eq!((s.instructions.as_str(), s.unreadable), ("draft", 1));
    }

    #[test]
    fn a_question_is_sent_only_when_its_place_is_clear() {
        let tool = |name: &str| {
            McpTool::parse(&json!({"name": name, "inputSchema": {
                "type":"object","properties":{"userQuestion":{"type":"string"}},"required":["userQuestion"]}}))
            .unwrap()
        };
        let (found, args) = question_call(&[tool("a")], "How many?").unwrap();
        assert_eq!(
            (found.name.as_str(), &args["userQuestion"]),
            ("a", &json!("How many?"))
        );
        assert!(question_call(&[tool("a"), tool("b")], "x").is_none());
        assert!(question_call(&[], "x").is_none());
    }
}

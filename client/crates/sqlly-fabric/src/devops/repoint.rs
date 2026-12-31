//! Direct Lake models that still read another stage's data.
//!
//! "When you deploy a Direct Lake semantic model, it doesn't automatically
//! bind to items in the target stage"
//! (<https://learn.microsoft.com/en-us/fabric/cicd/deployment-pipelines/understand-the-deployment-process>).
//! The source is a shared expression: `Sql.Database(server, database)` for
//! Direct Lake on SQL, `AzureStorage.DataLake(url)` for Direct Lake on
//! OneLake, where the URL may be put together from text parameters
//! (<https://learn.microsoft.com/en-us/fabric/fundamentals/direct-lake-develop>).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::deployment::StageAssignment;
use crate::direct_lake::extract_direct_lake_tables;
use crate::model::{Inventory, Item, ItemType, ResourceKey};
use crate::rest::{FabricClient, FabricTransport, Sleeper};

use super::Coverage;

/// Where a model's expression points.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LakeSource {
    /// Direct Lake on SQL. `database` is an item id or a name.
    Sql { server: String, database: String },
    /// Direct Lake on OneLake; ids or names, as the URL has them.
    OneLake { workspace: String, item: String },
    /// An expression SQLLY could not work out.
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The source is in the model's own workspace.
    SameWorkspace,
    /// The source is in another stage of the model's pipeline.
    WrongStage {
        actual: Box<Item>,
        actual_stage: String,
        /// The item of the same type and name beside the model.
        expected: Option<Box<Item>>,
    },
    /// The source is in a workspace outside the model's pipeline; often a
    /// shared source and meant that way.
    OtherWorkspace {
        actual: Box<Item>,
    },
    /// The source is not among the loaded items.
    NotFound,
    Unreadable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFinding {
    pub model: ResourceKey,
    pub model_name: String,
    /// The expression's name in the model.
    pub expression: String,
    pub source: LakeSource,
    pub verdict: Verdict,
}

/// The model's named expressions, from TMDL or `model.bim`.
fn expressions(def: &DecodedDefinition) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let path = part.path.to_ascii_lowercase();
        if path.ends_with(".tmdl") {
            read_tmdl_expressions(text, &mut out);
        } else if path.ends_with(".bim")
            && let Ok(root) = serde_json::from_str::<Value>(text)
        {
            let list = root
                .pointer("/model/expressions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten();
            for e in list {
                let body = match e.get("expression") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(lines)) => lines
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => continue,
                };
                if let Some(name) = e.get("name").and_then(Value::as_str) {
                    out.insert(name.to_string(), body);
                }
            }
        }
    }
    out
}

/// `expression Name = …` at the outer level, with the more indented lines
/// that follow it.
fn read_tmdl_expressions(text: &str, out: &mut BTreeMap<String, String>) {
    let indent = |line: &str| line.len() - line.trim_start().len();
    let mut current: Option<(usize, String, String)> = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((level, _, body)) = &mut current
            && indent(line) > *level
        {
            body.push('\n');
            body.push_str(line.trim());
            continue;
        }
        if let Some((_, name, body)) = current.take() {
            out.insert(name, body);
        }
        if let Some(rest) = line.trim_start().strip_prefix("expression ")
            && let Some((name, body)) = split_name(rest.trim_start())
        {
            current = Some((indent(line), name, body.trim().to_string()));
        }
    }
    if let Some((_, name, body)) = current {
        out.insert(name, body);
    }
}

/// `'My name' = body` or `Name = body`.
fn split_name(text: &str) -> Option<(String, &str)> {
    if let Some(rest) = text.strip_prefix('\'') {
        let mut name = String::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((at, c)) = chars.next() {
            if c != '\'' {
                name.push(c);
            } else if matches!(chars.peek(), Some((_, '\''))) {
                name.push('\'');
                chars.next();
            } else {
                let body = rest[at + 1..].trim_start().strip_prefix('=')?;
                return Some((name, body));
            }
        }
        return None;
    }
    let (name, body) = text.split_once('=')?;
    Some((name.trim().to_string(), body))
}

/// The arguments of the first `function(` call in `m`, split at top-level
/// commas.
fn call_arguments(m: &str, function: &str) -> Option<Vec<String>> {
    let at = m.find(function)? + function.len();
    let rest = m[at..].trim_start().strip_prefix('(')?;
    let mut args = vec![String::new()];
    let (mut depth, mut in_text) = (0usize, false);
    for c in rest.chars() {
        if c == '"' {
            in_text = !in_text;
        }
        if !in_text {
            match c {
                '(' | '[' | '{' => depth += 1,
                ')' if depth == 0 => return Some(args),
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    args.push(String::new());
                    continue;
                }
                _ => {}
            }
        }
        args.last_mut()?.push(c);
    }
    None
}

/// The text of `"a" & Name & "b"`, where a name is a text parameter of the
/// model. `None` for anything else.
fn text_value(m: &str, parameters: &BTreeMap<String, String>, depth: usize) -> Option<String> {
    if depth > 8 {
        return None;
    }
    let mut out = String::new();
    let mut rest = m.trim();
    loop {
        if let Some(text) = rest.strip_prefix('"') {
            let mut end = None;
            let mut chars = text.char_indices().peekable();
            while let Some((at, c)) = chars.next() {
                if c != '"' {
                    out.push(c);
                } else if matches!(chars.peek(), Some((_, '"'))) {
                    out.push('"');
                    chars.next();
                } else {
                    end = Some(at + 1);
                    break;
                }
            }
            rest = text[end?..].trim_start();
        } else {
            let end = rest.find('&').unwrap_or(rest.len());
            let name = rest[..end].trim();
            let name = name
                .strip_prefix("#\"")
                .and_then(|n| n.strip_suffix('"'))
                .unwrap_or(name);
            let value = parameters.get(name)?;
            // `"value" meta [IsParameterQuery = true, …]`.
            let value = value.split(" meta ").next().unwrap_or(value);
            out.push_str(&text_value(value, parameters, depth + 1)?);
            rest = &rest[end..];
        }
        match rest.strip_prefix('&') {
            Some(more) => rest = more.trim_start(),
            None if rest.is_empty() => return Some(out),
            None => return None,
        }
    }
}

fn read_source(body: &str, all: &BTreeMap<String, String>) -> Option<LakeSource> {
    if body.contains("AzureStorage.DataLake") {
        let url = call_arguments(body, "AzureStorage.DataLake")
            .and_then(|args| text_value(args.first()?, all, 0));
        let ids = url.as_deref().and_then(|url| {
            let mut path = url.strip_prefix("https://")?.split('/').skip(1);
            let workspace = path.next().filter(|p| !p.is_empty())?;
            let item = path.next().filter(|p| !p.is_empty())?;
            Some((workspace.to_string(), item.to_string()))
        });
        return Some(match ids {
            Some((workspace, item)) => LakeSource::OneLake { workspace, item },
            None => LakeSource::Unreadable,
        });
    }
    if body.contains("Sql.Database") {
        let args = call_arguments(body, "Sql.Database").unwrap_or_default();
        let text = |i: usize| args.get(i).and_then(|a| text_value(a, all, 0));
        return Some(match (text(0), text(1)) {
            (Some(server), Some(database)) => LakeSource::Sql { server, database },
            _ => LakeSource::Unreadable,
        });
    }
    // The connector for Direct Lake on SQL whose arguments Microsoft has not
    // documented.
    body.contains("OneLake.SqlAnalytics")
        .then_some(LakeSource::Unreadable)
}

fn find_source<'a>(source: &LakeSource, inv: &'a Inventory) -> Option<&'a Item> {
    match source {
        LakeSource::Sql { database, .. } => inv
            .items
            .iter()
            .find(|i| i.key.item_id.eq_ignore_ascii_case(database)),
        LakeSource::OneLake { workspace, item } => {
            // `Name.Lakehouse` when the URL uses names instead of ids.
            let named = |i: &Item| {
                item.rsplit_once('.').is_some_and(|(name, kind)| {
                    i.display_name == name && i.item_type.api_name().eq_ignore_ascii_case(kind)
                })
            };
            let in_workspace = |i: &Item| {
                i.key.workspace_id.eq_ignore_ascii_case(workspace)
                    || inv
                        .workspace(&i.key.workspace_id)
                        .is_some_and(|w| &w.display_name == workspace)
            };
            inv.items
                .iter()
                .find(|i| i.key.item_id.eq_ignore_ascii_case(item))
                .or_else(|| inv.items.iter().find(|i| named(i) && in_workspace(i)))
        }
        LakeSource::Unreadable => None,
    }
}

/// Where each source of a Direct Lake model points; empty for any other
/// model. `stages` is [`crate::deployment::stage_assignments`].
pub fn check_model(
    model: &Item,
    def: &DecodedDefinition,
    inv: &Inventory,
    stages: &BTreeMap<String, StageAssignment>,
) -> Vec<SourceFinding> {
    if extract_direct_lake_tables(def).is_empty() {
        return Vec::new();
    }
    let all = expressions(def);
    let stage_of = |ws: &str| stages.get(&ws.to_ascii_lowercase());
    let finding = |expression: &str, source: LakeSource, verdict: Verdict| SourceFinding {
        model: model.key.clone(),
        model_name: model.display_name.clone(),
        expression: expression.to_string(),
        source,
        verdict,
    };
    let mut out = Vec::new();
    for (name, body) in &all {
        let Some(source) = read_source(body, &all) else {
            continue;
        };
        let verdict = match find_source(&source, inv) {
            None if source == LakeSource::Unreadable => Verdict::Unreadable,
            None => Verdict::NotFound,
            Some(i) if i.key.workspace_id == model.key.workspace_id => Verdict::SameWorkspace,
            Some(actual) => {
                let here = stage_of(&model.key.workspace_id);
                match stage_of(&actual.key.workspace_id) {
                    Some(there) if here.is_some_and(|h| h.pipeline_id == there.pipeline_id) => {
                        Verdict::WrongStage {
                            actual: Box::new(actual.clone()),
                            actual_stage: there.stage_name.clone(),
                            expected: inv
                                .items_in(&model.key.workspace_id)
                                .find(|i| {
                                    i.item_type == actual.item_type
                                        && i.display_name == actual.display_name
                                })
                                .map(|i| Box::new(i.clone())),
                        }
                    }
                    _ => Verdict::OtherWorkspace {
                        actual: Box::new(actual.clone()),
                    },
                }
            }
        };
        out.push(finding(name, source, verdict));
    }
    if out.is_empty() {
        out.push(finding("", LakeSource::Unreadable, Verdict::Unreadable));
    }
    out
}

/// Whether an item's definition is worth reading for this check.
pub fn is_candidate(item: &Item) -> bool {
    item.item_type == ItemType::SemanticModel
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Reads the semantic models of a workspace and checks where their
    /// Direct Lake tables read from.
    pub async fn check_model_sources(
        &self,
        workspace_id: &str,
        inv: &Inventory,
        stages: &BTreeMap<String, StageAssignment>,
        on_each: impl FnMut(usize, usize),
    ) -> (Vec<SourceFinding>, Coverage) {
        let models: Vec<&Item> = inv
            .items_in(workspace_id)
            .filter(|i| is_candidate(i))
            .collect();
        let (read, mut coverage) = self.read_items(&models, on_each).await;
        coverage.add_unlisted(inv, &[workspace_id.to_string()]);
        let findings = read
            .iter()
            .flat_map(|(model, def)| check_model(model, def, inv, stages))
            .collect();
        (findings, coverage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};
    use crate::model::{Environment, FactSource, Workspace};

    const LAKE_DEV: &str = "11111111-0000-0000-0000-000000000001";
    const LAKE_TEST: &str = "11111111-0000-0000-0000-000000000002";

    fn definition(expressions: &str) -> DecodedDefinition {
        let part = |path: &str, text: &str| DecodedPart {
            path: path.to_string(),
            kind: PartKind::Tmdl,
            bytes: Vec::new(),
            sha256: String::new(),
            text: Some(text.to_string()),
        };
        DecodedDefinition {
            parts: vec![
                part(
                    "definition/tables/Sales.tmdl",
                    "table Sales\n\tpartition Sales = entity\n\t\tmode: directLake\n",
                ),
                part("definition/expressions.tmdl", expressions),
            ],
            ..Default::default()
        }
    }

    fn item(ws: &str, id: &str, kind: ItemType, name: &str) -> Item {
        Item {
            key: ResourceKey {
                workspace_id: ws.into(),
                item_id: id.into(),
            },
            item_type: kind,
            display_name: name.into(),
            description: None,
            folder_id: None,
        }
    }

    fn check(expressions: &str) -> Vec<SourceFinding> {
        let workspace = |id: &str| Workspace {
            id: id.into(),
            display_name: format!("Sales {id}"),
            description: None,
            capacity_id: None,
            environment: None,
        };
        let model = item("test", "m", ItemType::SemanticModel, "Sales");
        let inv = Inventory {
            workspaces: vec![workspace("dev"), workspace("test"), workspace("shared")],
            items: vec![
                item("dev", LAKE_DEV, ItemType::Lakehouse, "Gold"),
                item("test", LAKE_TEST, ItemType::Lakehouse, "Gold"),
                item("shared", "s", ItemType::Lakehouse, "Shared"),
                model.clone(),
            ],
            failed_workspaces: Vec::new(),
            complete: true,
            source: FactSource::SampleData,
            observed_at: Default::default(),
        };
        let stages = ["dev", "test"]
            .iter()
            .enumerate()
            .map(|(order, ws)| {
                let stage = StageAssignment {
                    pipeline_id: "p".into(),
                    pipeline_name: "Sales".into(),
                    stage_id: ws.to_string(),
                    stage_name: ws.to_string(),
                    order: order as u32,
                    environment: Environment::Dev,
                };
                (ws.to_string(), stage)
            })
            .collect();
        check_model(&model, &definition(expressions), &inv, &stages)
    }

    #[test]
    fn a_deployed_model_that_reads_dev_is_found_with_the_right_source() {
        let found = check(&format!(
            "expression 'DirectLake - Sales' =\n\t\tlet\n\t\t\tSource = AzureStorage.DataLake(\"https://onelake.dfs.fabric.microsoft.com/dev/{LAKE_DEV}\", [HierarchicalNavigation=true])\n\t\tin\n\t\t\tSource\n\tannotation x = 1\n"
        ));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].expression, "DirectLake - Sales");
        let Verdict::WrongStage {
            actual_stage,
            expected: Some(expected),
            ..
        } = &found[0].verdict
        else {
            panic!("{:?}", found[0].verdict)
        };
        assert_eq!(actual_stage, "dev");
        assert_eq!(expected.key.item_id, LAKE_TEST);
    }

    #[test]
    fn text_parameters_are_followed() {
        let found = check(&format!(
            "expression Lake =\n\tlet Source = AzureStorage.DataLake(\"https://onelake.dfs.fabric.microsoft.com/\" & WorkspaceId & \"/\" & #\"Lake Id\", [HierarchicalNavigation = true]) in Source\n\nexpression WorkspaceId = \"test\" meta [IsParameterQuery = true, Type = \"Text\"]\n\nexpression 'Lake Id' = \"{LAKE_TEST}\" meta [IsParameterQuery = true]\n"
        ));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].verdict, Verdict::SameWorkspace);
    }

    #[test]
    fn a_name_or_unknown_expression_is_never_called_correct() {
        let verdict = |m: &str| check(&format!("expression E = {m}\n"))[0].verdict.clone();
        assert_eq!(
            verdict("Sql.Database(\"host\", \"Gold\")"),
            Verdict::NotFound
        );
        assert_eq!(verdict("Sql.Database(Server, \"x\")"), Verdict::Unreadable);
        assert_eq!(verdict("OneLake.SqlAnalytics(1)"), Verdict::Unreadable);
        assert_eq!(verdict("1"), Verdict::Unreadable);
        assert!(matches!(
            verdict("Sql.Database(\"host\", \"s\")"),
            Verdict::OtherWorkspace { .. }
        ));
    }
}

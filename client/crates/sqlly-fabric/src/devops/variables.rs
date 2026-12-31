//! Which library variable a value comes from, and what it is in each
//! workspace.
//!
//! Notebooks read variables with `$(/**/library/variable)` or
//! `getLibrary("library").variable`
//! (<https://learn.microsoft.com/en-us/fabric/data-engineering/notebookutils/notebookutils-variable-library>);
//! pipelines declare them under `libraryVariables`. A workspace has one
//! active value set per library
//! (<https://learn.microsoft.com/en-us/rest/api/fabric/variablelibrary/items/get-variable-library>).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::model::{Inventory, Item, ItemType, ListingFailure, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Sleeper, encode_path_segment, json_str, non_empty,
};
use crate::var_matrix::{VariableLibrarySpec, parse_variable_library};

use super::Coverage;

/// One place that reads a library variable.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct VariableUse {
    pub library: String,
    pub variable: String,
    pub item: ResourceKey,
    pub item_name: String,
    /// The definition file with the use.
    pub file: String,
}

/// A variable library as it is in one workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceLibrary {
    pub key: ResourceKey,
    pub spec: VariableLibrarySpec,
    /// The active value set; `None` when Fabric did not say.
    pub active_set: Option<String>,
}

/// What a variable is worth in one workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageValue {
    /// From the active value set, or the default it does not override.
    Value { value: String, from_set: bool },
    /// The active value set is unknown, so only the default can be shown.
    DefaultOnly(String),
    /// The workspace has the library, but not this variable.
    MissingVariable,
    /// The workspace has no library of this name.
    MissingLibrary,
}

/// Whether items of this type can read library variables.
pub fn reads_variables(item_type: &ItemType) -> bool {
    match item_type {
        ItemType::Notebook
        | ItemType::DataPipeline
        | ItemType::CopyJob
        | ItemType::Dataflow
        | ItemType::Lakehouse
        | ItemType::Eventstream
        | ItemType::SparkJobDefinition => true,
        ItemType::Other(name) => matches!(
            name.as_str(),
            "UserDataFunction" | "ApacheAirflowJob" | "DataBuildToolJob"
        ),
        _ => false,
    }
}

pub fn is_library(item: &Item) -> bool {
    item.item_type == ItemType::from_api("VariableLibrary")
}

static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\$\(/\*\*/([^/()\r\n]+)/([^/()\r\n]+)\)").expect("static pattern")
});
static GET_LIBRARY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:([A-Za-z_][A-Za-z0-9_]*)\s*(?:=|<-)\s*)?notebookutils\.variableLibrary\.getLibrary\(\s*\\?["']([^"'\\]+)\\?["']\s*\)(?:[.$]([A-Za-z_][A-Za-z0-9_]*))?"#,
    )
    .expect("static pattern")
});

/// Every use of a library variable in one item's definition.
pub fn find_uses(item: &Item, def: &DecodedDefinition) -> Vec<VariableUse> {
    let mut out = BTreeSet::new();
    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };
        let mut add = |library: &str, variable: &str| {
            out.insert(VariableUse {
                library: library.trim().to_string(),
                variable: variable.trim().to_string(),
                item: item.key.clone(),
                item_name: item.display_name.clone(),
                file: part.path.clone(),
            });
        };
        for m in REFERENCE.captures_iter(text) {
            add(&m[1], &m[2]);
        }
        for m in GET_LIBRARY.captures_iter(text) {
            let library = &m[2];
            if let Some(variable) = m.get(3).filter(|v| v.as_str() != "getVariable") {
                add(library, variable.as_str());
            }
            if let Some(handle) = m.get(1) {
                for variable in handle_uses(text, handle.as_str()) {
                    add(library, &variable);
                }
            }
        }
        if let Ok(root) = serde_json::from_str::<Value>(text) {
            pipeline_uses(&root, &mut add);
        }
    }
    out.into_iter().collect()
}

/// `vl.name`, `vl["name"]`, `vl.getVariable("name")` and R's `vl$name()`.
fn handle_uses(text: &str, handle: &str) -> Vec<String> {
    let pattern = format!(
        r#"\b{handle}(?:\.getVariable\(\s*\\?["']([^"'\\]+)|\[\s*\\?["']([^"'\\]+)|[.$]([A-Za-z_][A-Za-z0-9_]*))"#
    );
    // The handle is an identifier, so the pattern always compiles.
    let Ok(regex) = Regex::new(&pattern) else {
        return Vec::new();
    };
    regex
        .captures_iter(text)
        .filter_map(|m| m.get(1).or(m.get(2)).or(m.get(3)))
        .map(|m| m.as_str().to_string())
        .filter(|name| name != "getVariable")
        .collect()
}

/// Entries of any `libraryVariables` object that name their library and
/// variable.
fn pipeline_uses(v: &Value, add: &mut impl FnMut(&str, &str)) {
    match v {
        Value::Object(map) => {
            if let Some(Value::Object(declared)) = map.get("libraryVariables") {
                for entry in declared.values() {
                    if let (Some(library), Some(variable)) = (
                        non_empty(json_str(entry, "libraryName")),
                        non_empty(json_str(entry, "variableName")),
                    ) {
                        add(&library, &variable);
                    }
                }
            }
            map.values().for_each(|v| pipeline_uses(v, add));
        }
        Value::Array(list) => list.iter().for_each(|v| pipeline_uses(v, add)),
        _ => {}
    }
}

/// The value of `library`.`variable` in one workspace.
pub fn value_in(
    libraries: &[WorkspaceLibrary],
    workspace_id: &str,
    library: &str,
    variable: &str,
) -> StageValue {
    let Some(found) = libraries
        .iter()
        .find(|l| l.key.workspace_id == workspace_id && l.spec.library_name == library)
    else {
        return StageValue::MissingLibrary;
    };
    let Some(spec) = found.spec.variables.iter().find(|v| v.name == variable) else {
        return StageValue::MissingVariable;
    };
    let default = spec.default_value.clone();
    let Some(active) = &found.active_set else {
        return if found.spec.value_sets.is_empty() {
            StageValue::Value {
                value: default,
                from_set: false,
            }
        } else {
            StageValue::DefaultOnly(default)
        };
    };
    match found
        .spec
        .value_sets
        .get(active)
        .and_then(|s| s.get(variable))
    {
        Some(value) => StageValue::Value {
            value: value.clone(),
            from_set: true,
        },
        None => StageValue::Value {
            value: default,
            from_set: false,
        },
    }
}

/// One variable with its value per workspace and the items that read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableRow {
    pub library: String,
    pub variable: String,
    /// In the order of the workspaces asked for.
    pub values: Vec<StageValue>,
    pub uses: Vec<VariableUse>,
}

impl VariableRow {
    /// Some item reads the variable in a workspace that does not have it.
    pub fn is_broken(&self, workspaces: &[String]) -> bool {
        self.values.iter().zip(workspaces).any(|(value, ws)| {
            matches!(
                value,
                StageValue::MissingLibrary | StageValue::MissingVariable
            ) && self.uses.iter().any(|u| &u.item.workspace_id == ws)
        })
    }
}

/// Every declared or used variable, by library and name.
pub fn variable_rows(
    workspaces: &[String],
    libraries: &[WorkspaceLibrary],
    uses: &[VariableUse],
) -> Vec<VariableRow> {
    let mut rows: BTreeMap<(String, String), Vec<VariableUse>> = BTreeMap::new();
    for l in libraries {
        for v in &l.spec.variables {
            rows.entry((l.spec.library_name.clone(), v.name.clone()))
                .or_default();
        }
    }
    for u in uses {
        rows.entry((u.library.clone(), u.variable.clone()))
            .or_default()
            .push(u.clone());
    }
    rows.into_iter()
        .map(|((library, variable), uses)| VariableRow {
            values: workspaces
                .iter()
                .map(|ws| value_in(libraries, ws, &library, &variable))
                .collect(),
            library,
            variable,
            uses,
        })
        .collect()
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// The library's active value set in its workspace.
    pub async fn active_value_set(&self, key: &ResourceKey) -> Result<Option<String>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/variableLibraries/{}",
            self.base(),
            encode_path_segment(&key.workspace_id),
            encode_path_segment(&key.item_id)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        let root: Value = serde_json::from_str(&reply.body)
            .map_err(|e| ApiError::InvalidResponse(format!("variable library: {e}")))?;
        Ok(root
            .get("properties")
            .and_then(|p| non_empty(json_str(p, "activeValueSetName"))))
    }

    /// Reads the variable libraries of the workspaces and every item that can
    /// use them.
    pub async fn read_variables(
        &self,
        workspaces: &[String],
        inv: &Inventory,
        on_each: impl FnMut(usize, usize),
    ) -> (Vec<VariableRow>, Coverage) {
        let mut items: Vec<&Item> = inv
            .items
            .iter()
            .filter(|i| {
                workspaces.contains(&i.key.workspace_id)
                    && (is_library(i) || reads_variables(&i.item_type))
            })
            .collect();
        // Libraries first, so the item limit never leaves one out.
        items.sort_by_key(|i| !is_library(i));
        let (read, mut coverage) = self.read_items(&items, on_each).await;
        coverage.add_unlisted(inv, workspaces);
        let mut libraries = Vec::new();
        let mut uses = Vec::new();
        for (item, def) in &read {
            if !is_library(item) {
                uses.extend(find_uses(item, def));
                continue;
            }
            let Ok(spec) = parse_variable_library(&item.display_name, def) else {
                coverage.read -= 1;
                coverage
                    .unread
                    .push((item.display_name.clone(), ListingFailure::Other));
                continue;
            };
            libraries.push(WorkspaceLibrary {
                key: item.key.clone(),
                spec,
                // Unknown: the row then says it shows the default.
                active_set: self.active_value_set(&item.key).await.unwrap_or_default(),
            });
        }
        (variable_rows(workspaces, &libraries, &uses), coverage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedPart, PartKind};
    use crate::var_matrix::VariableSpec;

    fn uses(text: &str) -> Vec<(String, String)> {
        let item = Item {
            key: ResourceKey {
                workspace_id: "dev".into(),
                item_id: "i".into(),
            },
            item_type: ItemType::Notebook,
            display_name: "Load".into(),
            description: None,
            folder_id: None,
        };
        let def = DecodedDefinition {
            parts: vec![DecodedPart {
                path: "content".into(),
                kind: PartKind::Text,
                bytes: Vec::new(),
                sha256: String::new(),
                text: Some(text.to_string()),
            }],
            ..Default::default()
        };
        find_uses(&item, &def)
            .into_iter()
            .map(|u| (u.library, u.variable))
            .collect()
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_string(), b.to_string())
    }

    #[test]
    fn finds_each_documented_way_to_read_a_variable() {
        assert_eq!(
            uses("x = notebookutils.variableLibrary.get(\"$(/**/cfg/host)\")"),
            [pair("cfg", "host")]
        );
        assert_eq!(
            uses(
                "vl = notebookutils.variableLibrary.getLibrary(\"cfg\")\na = vl.host\nb = vl[\"port\"]\nc = vl.getVariable('user')\nmyvl.other"
            ),
            [
                pair("cfg", "host"),
                pair("cfg", "port"),
                pair("cfg", "user")
            ]
        );
        assert_eq!(
            uses(
                r#"{"properties":{"libraryVariables":{"cfg_host":{"type":"String","libraryName":"cfg","variableName":"host"}}}}"#
            ),
            [pair("cfg", "host")]
        );
    }

    fn library(ws: &str, active: Option<&str>) -> WorkspaceLibrary {
        WorkspaceLibrary {
            key: ResourceKey {
                workspace_id: ws.into(),
                item_id: format!("lib-{ws}"),
            },
            spec: VariableLibrarySpec {
                library_name: "cfg".into(),
                variables: ["host", "port"]
                    .map(|name| VariableSpec {
                        name: name.into(),
                        value_type: "String".into(),
                        default_value: format!("default {name}"),
                        note: None,
                    })
                    .to_vec(),
                value_sets: [(
                    "Prod".to_string(),
                    [("host".to_string(), "prod host".to_string())].into(),
                )]
                .into(),
            },
            active_set: active.map(str::to_string),
        }
    }

    #[test]
    fn a_value_follows_the_active_set_and_falls_back_to_the_default() {
        let libs = [library("prod", Some("Prod")), library("dev", None)];
        let value = |v: &str, from_set| StageValue::Value {
            value: v.to_string(),
            from_set,
        };
        assert_eq!(
            value_in(&libs, "prod", "cfg", "host"),
            value("prod host", true)
        );
        assert_eq!(
            value_in(&libs, "prod", "cfg", "port"),
            value("default port", false)
        );
        // Unknown active set: the default is not presented as the value.
        assert_eq!(
            value_in(&libs, "dev", "cfg", "host"),
            StageValue::DefaultOnly("default host".into())
        );
        assert_eq!(
            value_in(&libs, "prod", "cfg", "nope"),
            StageValue::MissingVariable
        );
        assert_eq!(
            value_in(&libs, "test", "cfg", "host"),
            StageValue::MissingLibrary
        );
    }

    #[test]
    fn a_use_of_a_missing_variable_is_broken_only_where_it_is_read() {
        let used = VariableUse {
            library: "cfg".into(),
            variable: "gone".into(),
            item: ResourceKey {
                workspace_id: "prod".into(),
                item_id: "n".into(),
            },
            item_name: "Load".into(),
            file: "f".into(),
        };
        let libs = [library("prod", Some("Prod"))];
        let rows = variable_rows(&["prod".to_string()], &libs, &[used]);
        assert_eq!(rows.len(), 3);
        let gone = rows.iter().find(|r| r.variable == "gone").unwrap();
        assert!(gone.is_broken(&["prod".to_string()]));
        assert!(!gone.is_broken(&["test".to_string()]));
    }
}

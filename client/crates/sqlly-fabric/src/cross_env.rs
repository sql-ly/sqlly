//! Item IDs in a definition that point into another environment, or at
//! nothing SQLLY loaded.
//!
//! The scan looks for whole GUIDs in a definition's text parts, the same
//! way lineage finds item IDs. A GUID that is a listed item in a workspace
//! with a different environment label is a cross-environment reference (a
//! Prod pipeline reading a Dev lakehouse). A GUID that matches nothing
//! loaded is reported only where the definition says it names an item (a
//! pipeline activity's `artifactId`, a notebook's `default_lakehouse`, …),
//! because definitions carry many other GUIDs (connections, logical IDs).
//! Nothing is matched by name.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::definition::DecodedDefinition;
use crate::model::{Environment, Item, ResourceKey, Workspace};
use crate::snapshot::{DefinitionStatus, Snapshot};

/// Keys whose value names another Fabric item.
const NOTEBOOK_ITEM_KEYS: &[&str] = &["default_lakehouse", "default_warehouse"];

fn names_an_item(key: &str) -> bool {
    crate::evidence::PIPELINE_ITEM_KEYS
        .iter()
        .chain(NOTEBOOK_ITEM_KEYS)
        .any(|k| k.eq_ignore_ascii_case(key))
}

/// What SQLLY knows about a workspace's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceEnv {
    pub environment: Environment,
    /// `(pipeline id, stage order)` when assigned to a pipeline stage.
    pub stage: Option<(String, u32)>,
}

impl WorkspaceEnv {
    /// Different environments: different stages of one pipeline, else
    /// different Dev/Test/Prod labels.
    pub fn differs_from(&self, other: &WorkspaceEnv) -> bool {
        match (&self.stage, &other.stage) {
            (Some((p1, o1)), Some((p2, o2))) if p1 == p2 => o1 != o2,
            _ => self.environment != other.environment,
        }
    }
}

/// Lowercase workspace id to its environment, for workspaces that have one.
pub fn workspace_envs(
    workspaces: &[Workspace],
    stages: &BTreeMap<String, crate::deployment::StageAssignment>,
) -> BTreeMap<String, WorkspaceEnv> {
    workspaces
        .iter()
        .filter_map(|ws| {
            let id = ws.id.to_ascii_lowercase();
            let stage = stages.get(&id);
            let environment = stage
                .map(|s| s.environment)
                .or(ws.environment.map(|l| l.environment))?;
            Some((
                id,
                WorkspaceEnv {
                    environment,
                    stage: stage.map(|s| (s.pipeline_id.clone(), s.order)),
                },
            ))
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FindingKind {
    /// The ID is an item in a workspace of another environment.
    CrossEnvironment { target: ResourceKey },
    /// The ID sits where an item is named but matches no loaded item or
    /// workspace. Not an error: the item may be in a workspace not loaded.
    UnknownId,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct EnvFinding {
    pub owner: ResourceKey,
    pub kind: FindingKind,
    /// Lowercase.
    pub id: String,
    pub part_path: String,
    pub location: FindingLocation,
}

/// Where in a definition part an ID sits.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FindingLocation {
    /// JSON parts: an RFC 6901 pointer (`/properties/activities/0/…`).
    JsonPointer(String),
    /// Text parts: the 1-based line.
    Line(usize),
}

/// What the scan needs to know about the loaded tenant.
pub struct EnvIndex<'a> {
    items: BTreeMap<String, &'a Item>,
    workspaces: BTreeSet<String>,
    envs: &'a BTreeMap<String, WorkspaceEnv>,
}

impl<'a> EnvIndex<'a> {
    pub fn new(
        items: &'a [Item],
        workspaces: &[Workspace],
        envs: &'a BTreeMap<String, WorkspaceEnv>,
    ) -> Self {
        Self {
            items: items
                .iter()
                .map(|i| (i.key.item_id.to_ascii_lowercase(), i))
                .collect(),
            workspaces: workspaces
                .iter()
                .map(|w| w.id.to_ascii_lowercase())
                .chain(envs.keys().cloned())
                .collect(),
            envs,
        }
    }

    fn env(&self, workspace_id: &str) -> Option<&WorkspaceEnv> {
        self.envs.get(&workspace_id.to_ascii_lowercase())
    }

    /// Scans one owner's text parts, `(path, text)`.
    pub fn scan<'t>(
        &self,
        owner: &ResourceKey,
        parts: impl IntoIterator<Item = (&'t str, &'t str)>,
    ) -> Vec<EnvFinding> {
        let owner_env = self.env(&owner.workspace_id);
        let owner_id = owner.item_id.to_ascii_lowercase();
        let owner_ws = owner.workspace_id.to_ascii_lowercase();
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for (path, text) in parts {
            if path == ".platform" {
                continue;
            }
            for hit in guid_hits(text) {
                if hit.id == crate::evidence::EMPTY_GUID || hit.id == owner_id || hit.id == owner_ws
                {
                    continue;
                }
                let kind = if let Some(item) = self.items.get(&hit.id) {
                    let differs = match (owner_env, self.env(&item.key.workspace_id)) {
                        (Some(a), Some(b)) => a.differs_from(b),
                        _ => false,
                    };
                    if !differs {
                        continue;
                    }
                    FindingKind::CrossEnvironment {
                        target: item.key.clone(),
                    }
                } else if self.workspaces.contains(&hit.id)
                    || !hit.key.as_deref().is_some_and(names_an_item)
                {
                    continue;
                } else {
                    FindingKind::UnknownId
                };
                if seen.insert((hit.id.clone(), path.to_string())) {
                    out.push(EnvFinding {
                        owner: owner.clone(),
                        kind,
                        id: hit.id,
                        part_path: path.to_string(),
                        location: hit.location,
                    });
                }
            }
        }
        out
    }

    /// Findings for every decoded definition given.
    pub fn scan_definitions(
        &self,
        definitions: &[(ResourceKey, &DecodedDefinition)],
    ) -> Vec<EnvFinding> {
        let mut out: Vec<EnvFinding> = definitions
            .iter()
            .flat_map(|(owner, def)| {
                self.scan(
                    owner,
                    def.parts
                        .iter()
                        .filter_map(|p| p.text.as_deref().map(|t| (p.path.as_str(), t))),
                )
            })
            .collect();
        out.sort();
        out
    }

    /// Findings for every captured definition in a snapshot.
    pub fn scan_snapshot(&self, snapshot: &Snapshot) -> Vec<EnvFinding> {
        let mut out: Vec<EnvFinding> = snapshot
            .items
            .iter()
            .filter(|i| i.definition == DefinitionStatus::Captured)
            .flat_map(|i| {
                self.scan(
                    &i.key,
                    i.parts
                        .iter()
                        .filter_map(|p| p.text.as_deref().map(|t| (p.path.as_str(), t))),
                )
            })
            .collect();
        out.sort();
        out
    }
}

struct Hit {
    id: String,
    /// The JSON key (or `"key":` on a text line) the GUID is the value of.
    key: Option<String>,
    location: FindingLocation,
}

/// Every whole GUID in `text`, lowercase, with where it is.
fn guid_hits(text: &str) -> Vec<Hit> {
    if let Ok(v) = serde_json::from_str::<Value>(text)
        && (v.is_object() || v.is_array())
    {
        let mut out = Vec::new();
        walk_json(&v, &mut String::new(), None, &mut out);
        return out;
    }
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        for (at, id) in guids_in(line) {
            out.push(Hit {
                id,
                key: preceding_key(&line[..at]),
                location: FindingLocation::Line(n + 1),
            });
        }
    }
    out
}

fn walk_json(v: &Value, pointer: &mut String, key: Option<&str>, out: &mut Vec<Hit>) {
    match v {
        Value::Object(map) => {
            for (k, child) in map {
                let len = pointer.len();
                pointer.push('/');
                pointer.push_str(&k.replace('~', "~0").replace('/', "~1"));
                walk_json(child, pointer, Some(k), out);
                pointer.truncate(len);
            }
        }
        Value::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                let len = pointer.len();
                pointer.push('/');
                pointer.push_str(&i.to_string());
                walk_json(child, pointer, key, out);
                pointer.truncate(len);
            }
        }
        Value::String(s) => {
            for (_, id) in guids_in(s) {
                out.push(Hit {
                    id,
                    key: key.map(str::to_string),
                    location: FindingLocation::JsonPointer(pointer.clone()),
                });
            }
        }
        _ => {}
    }
}

/// Whether `s` is exactly one 8-4-4-4-12 GUID.
pub(crate) fn is_guid(s: &str) -> bool {
    s.len() == 36 && guids_in(s).len() == 1
}

/// `(byte offset, lowercase guid)` for each whole 8-4-4-4-12 GUID.
pub(crate) fn guids_in(s: &str) -> Vec<(usize, String)> {
    const SHAPE: [usize; 5] = [8, 4, 4, 4, 12];
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 36 <= b.len() {
        if (i > 0 && b[i - 1].is_ascii_alphanumeric()) || !b[i].is_ascii_hexdigit() {
            i += 1;
            continue;
        }
        let mut pos = i;
        let mut ok = true;
        for (g, len) in SHAPE.iter().enumerate() {
            if g > 0 {
                if b[pos] != b'-' {
                    ok = false;
                    break;
                }
                pos += 1;
            }
            if !b[pos..pos + len].iter().all(|c| c.is_ascii_hexdigit()) {
                ok = false;
                break;
            }
            pos += len;
        }
        if ok && !b.get(pos).is_some_and(|c| c.is_ascii_alphanumeric()) {
            out.push((i, s[i..pos].to_ascii_lowercase()));
            i = pos;
        } else {
            i += 1;
        }
    }
    out
}

/// In `"key": "…` before a GUID on one line, the key.
fn preceding_key(before: &str) -> Option<String> {
    let trimmed = before.trim_end().strip_suffix('"')?.trim_end();
    let trimmed = trimmed.strip_suffix(':')?.trim_end().strip_suffix('"')?;
    let start = trimmed.rfind('"')?;
    Some(trimmed[start + 1..].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EnvironmentLabel, ItemType, LabelSource};

    const DEV_WS: &str = "11111111-1111-4111-8111-111111111111";
    const PROD_WS: &str = "22222222-2222-4222-8222-222222222222";
    const LAB_WS: &str = "33333333-3333-4333-8333-333333333333";
    const DEV_LAKE: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const PROD_LAKE: &str = "aaaaaaaa-0000-4000-8000-000000000002";
    const PROD_LOAD: &str = "aaaaaaaa-0000-4000-8000-000000000003";
    const LAB_NB: &str = "aaaaaaaa-0000-4000-8000-000000000004";
    const GHOST: &str = "deadbeef-0000-4000-8000-00000000beef";

    fn ws(id: &str, env: Option<Environment>) -> Workspace {
        Workspace {
            id: id.into(),
            display_name: id.into(),
            description: None,
            capacity_id: None,
            environment: env.map(|environment| EnvironmentLabel {
                environment,
                source: LabelSource::WorkspaceName,
            }),
        }
    }

    fn item(ws: &str, id: &str, ty: &str) -> Item {
        Item {
            key: ResourceKey {
                workspace_id: ws.into(),
                item_id: id.into(),
            },
            item_type: ItemType::from_api(ty),
            display_name: id.into(),
            description: None,
            folder_id: None,
        }
    }

    fn setup() -> (Vec<Workspace>, Vec<Item>) {
        (
            vec![
                ws(DEV_WS, Some(Environment::Dev)),
                ws(PROD_WS, Some(Environment::Prod)),
                ws(LAB_WS, None),
            ],
            vec![
                item(DEV_WS, DEV_LAKE, "Lakehouse"),
                item(PROD_WS, PROD_LAKE, "Lakehouse"),
                item(PROD_WS, PROD_LOAD, "DataPipeline"),
                item(LAB_WS, LAB_NB, "Notebook"),
            ],
        )
    }

    fn owner() -> ResourceKey {
        ResourceKey {
            workspace_id: PROD_WS.into(),
            item_id: PROD_LOAD.into(),
        }
    }

    #[test]
    fn a_prod_pipeline_reading_a_dev_lakehouse_is_found_with_its_json_path() {
        let (workspaces, items) = setup();
        let envs = workspace_envs(&workspaces, &BTreeMap::new());
        let index = EnvIndex::new(&items, &workspaces, &envs);
        let text = format!(
            r#"{{"properties":{{"activities":[{{"inputs":[{{"artifactId":"{}","workspaceId":"{DEV_WS}"}}],"outputs":[{{"artifactId":"{PROD_LAKE}"}}]}}]}}}}"#,
            DEV_LAKE.to_uppercase()
        );
        let found = index.scan(&owner(), [("pipeline-content.json", text.as_str())]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].kind,
            FindingKind::CrossEnvironment {
                target: items[0].key.clone()
            }
        );
        assert_eq!(
            found[0].location,
            FindingLocation::JsonPointer("/properties/activities/0/inputs/0/artifactId".into())
        );
        assert_eq!(found[0].part_path, "pipeline-content.json");
    }

    #[test]
    fn unknown_ids_are_reported_only_where_an_item_is_named() {
        let (workspaces, items) = setup();
        let envs = workspace_envs(&workspaces, &BTreeMap::new());
        let index = EnvIndex::new(&items, &workspaces, &envs);
        let text = format!(
            r#"{{"activities":[{{"typeProperties":{{"notebookId":"{GHOST}","connection":"{}"}}}}],"logicalId":"00000000-0000-0000-0000-000000000000"}}"#,
            "cccccccc-0000-4000-8000-000000000009"
        );
        let found = index.scan(&owner(), [("pipeline-content.json", text.as_str())]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].kind, FindingKind::UnknownId);
        assert_eq!(found[0].id, GHOST);
    }

    #[test]
    fn text_parts_report_the_line_and_read_the_key_before_the_id() {
        let (workspaces, items) = setup();
        let envs = workspace_envs(&workspaces, &BTreeMap::new());
        let index = EnvIndex::new(&items, &workspaces, &envs);
        let text = format!(
            "# META {{\n# META   \"default_lakehouse\": \"{GHOST}\",\n# META   \"known\": \"{DEV_LAKE}\"\n"
        );
        let found = index.scan(&owner(), [("notebook-content.py", text.as_str())]);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().any(|f| f.kind == FindingKind::UnknownId && f.location == FindingLocation::Line(2)));
        assert!(
            found
                .iter()
                .any(|f| matches!(f.kind, FindingKind::CrossEnvironment { .. })
                    && f.location == FindingLocation::Line(3))
        );
    }

    #[test]
    fn same_environment_and_unlabeled_workspaces_are_not_findings() {
        let (workspaces, items) = setup();
        let envs = workspace_envs(&workspaces, &BTreeMap::new());
        let index = EnvIndex::new(&items, &workspaces, &envs);
        let text = format!(r#"{{"artifactId":"{PROD_LAKE}","itemId":"{LAB_NB}"}}"#);
        assert!(index.scan(&owner(), [("a.json", text.as_str())]).is_empty());
    }

    #[test]
    fn stages_of_one_pipeline_differ_by_order_even_with_one_label() {
        let a = WorkspaceEnv {
            environment: Environment::Test,
            stage: Some(("p".into(), 1)),
        };
        let b = WorkspaceEnv {
            environment: Environment::Test,
            stage: Some(("p".into(), 2)),
        };
        assert!(a.differs_from(&b));
        let c = WorkspaceEnv {
            environment: Environment::Test,
            stage: None,
        };
        assert!(!a.differs_from(&c));
    }

    #[test]
    fn guid_scan_needs_whole_tokens() {
        let s = format!("x{GHOST} {GHOST}0 {GHOST}");
        let hits = guids_in(&s);
        assert_eq!(hits.len(), 1);
        assert_eq!(
            preceding_key("  \"artifactId\": \""),
            Some("artifactId".into())
        );
        assert_eq!(preceding_key("artifactId = \""), None);
    }
}
